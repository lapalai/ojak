# omp-bridge

## 개요
omp의 `ojak-*` 모델 요청은 `127.0.0.1:4020` 브릿지로 오고, 브릿지가 세션마다 계정을 골라 계정별 omp gateway(4101–4199)로 넘긴다. gateway는 원래 omp auth broker(:8765) 또는 공식 CLI의 access-only 인증 소스에서 해당 계정 하나만 본다. 설계 문서: `docs/specs/2026-09-26-aam-account-bridge.md`.

**포트는 OS 사용자마다 한 묶음이다(`crates/protocol/src/ports.rs`).** 이 문서의 4020·4101–4199·8765는 기본 묶음(묶음 0)이다. 포트는 기계 전체에서 하나뿐이라 한 기계에서 OS 사용자 둘 이상이 omp 연결을 켜면 고정 포트가 부딪힌다. 그래서 `aam omp-broker connect`가 처음 연결할 때 묶음을 정해 `AAM_HOME/ports.json`(0600, 내 소유 파일만 읽음)에 적고 다시 바꾸지 않는다.
- 파일이 없으면 기본 묶음이다. 이전 설치와 사용자가 하나인 기계는 그대로다.
- 이 사용자가 이미 연결돼 있으면(연결 기록 `omp-broker.receipt.json` 또는 `bridge.json`이 있음) 기본 묶음을 그대로 적는다. 자기 서비스가 포트를 쓰고 있는 것을 다른 사용자로 오해하지 않는다.
- 그렇지 않으면 브릿지·broker 포트를 실제로 열어 보고 둘 다 빈 첫 묶음을 고른다. 묶음 n은 기본값에 200×n을 더한다(묶음 1: 4220 / 4301–4399 / 8965). 묶음은 10개다.
- 이 값을 쓰는 곳: 서비스의 브릿지 bind·gateway 포트 범위·broker 호출(`bridge.rs` `ports()`), omp `config.yml`의 `auth.broker.url`, broker LaunchAgent의 `--bind`(Windows는 서비스가 띄울 때), omp 확장 둘의 `INSTALLED_AAM_BRIDGE`(설치할 때 치환). 기본 묶음이면 plist·확장 내용이 이전 판과 바이트까지 같다.
- 대상이 아닌 것: 허브(`aam-hub` 4030·4031, 한 사용자에서만 돌린다), 내부 인증 listener(원래 OS 할당 포트), Orca 패치의 사용률 조회(`http://127.0.0.1:4020/v1/admission` 고정 — 다른 묶음을 쓰는 사용자에서는 Orca의 Ojak 대기 표시가 동작하지 않는다).

Claude·Codex는 Ojak에 등록된 기존 공식 CLI 로그인과 omp의 원래 공급자 로그인 중 하나만 있으면 된다. 같은 공급자·계정·워크스페이스가 양쪽에 있으면 broker를 우선해 중복 gateway를 만들지 않는다. Gemini(Antigravity)·Grok·Z.AI는 omp의 원래 공급자 로그인을 쓴다. 사용자는 원래 로그인 한 번만 하고, Ojak은 `ojak-*` 등록과 계정 배정을 자동 처리한다. 인증이 실제로 폐기됐을 때만 그 인증을 소유한 공식 CLI 또는 omp 공급자에서 다시 로그인한다.

## 구성
- 서비스 쪽: `crates/service/src/bridge.rs` — `Bridge::start`(`:693`), `handle_connection`(`:1155`)·`handle_public`(`:1196`), `stream`(`:1370`), `choose`(`:327`), `spawn_gateway`(`:1920`)
- 연결 예산·모델 대기열·본문 예약: `crates/service/src/bridge_admission.rs`(`Admission`·`Permit`·`BodyReservation`).
- launcher 쪽: `crates/launcher/src/omp_bridge.rs`(`aam omp-bridge`), `omp_broker.rs`(`aam omp-broker`); Windows 로그인 자동 실행과 감독은 `omp_broker_windows.rs`.
- 원래 omp 실행 파일: `aam_protocol::native_omp()` 한 곳에서 정한다(launcher `omp_bridge.rs`·`omp_broker.rs`, 서비스 `bridge.rs`가 함께 쓴다). 환경 변수 `OMP_NATIVE_BIN`이 있으면 그 경로다. 없으면 기본 위치(macOS `~/.local/bin/omp`, Windows `%LOCALAPPDATA%\omp\omp.exe`)를 쓰고, 거기 파일이 없을 때만 `PATH`의 절대 경로 폴더와 macOS의 `/usr/local/bin`·`/opt/homebrew/bin`에서 찾는다. `omp update`가 바꾸는 파일은 기본 위치이므로 기본 위치가 항상 우선이다.
- 공식 CLI 인증: `crates/adapters/src/access*.rs`, `crates/service/src/bridge_native.rs`. Claude는 프로필별 macOS 키체인(항목이 없을 때만 `.credentials.json`)·Windows 인증 파일·Linux `.credentials.json`(0.38.0), Codex는 파일 기반 `auth.json`을 읽는다. Codex의 다른 저장소 모드는 오래된 파일로 대체하지 않고 명시적으로 거절한다. 프로필·워크스페이스는 읽기 전후 공식 CLI로 확인한다.
- 갱신 소유권: Claude의 공식 `/usage` 무추론 명령, Codex app-server의 `account/read {refreshToken:true}`가 원래 저장소와 잠금 규칙으로 갱신한다. Ojak은 refresh token을 복사·저장·재발급하지 않으며 access token과 실제 만료 시각만 메모리에서 중개한다.
- omp 확장: `integrations/omp/aam-accounts.js` (설치 위치 `${PI_CODING_AGENT_DIR:-~/.omp/agent}/extensions/aam-accounts`)
- 모델 목록(`aam-accounts.js`, 테스트 `node --test integrations/omp/aam-accounts.test.mjs`): ① `fetchDynamicModels`가 브릿지 `GET /v1/models`에서 해당 원래 공급자(`owned_by`) 행만 받아 `provider/` 접두어를 떼고 Ojak 공급자 목록으로 쓴다. omp가 `models.db`에 24시간 캐시하므로 다음 실행부터 시작 즉시 보인다. ② `modifyModels`는 원래 공급자 행이 있으면 같은 id를 그 정보(thinking 단계·비용)로 덮어쓰고, 없으면 ①의 행을 남긴다. 예전에는 ②만 있어서 새 omp 시작 직후 원래 공급자 채팅 모델이 오기 전에 복사돼 이미지·TTS 모델만 보이는 일이 있었다(2026-10-03).
- `openai-codex`의 GPT-6.2/6.3 Astra: gateway가 수준을 생략하면 브릿지가 Codex의 `low`, `medium`, `high`, `xhigh`, `max`를 보충한다(`ultra`는 omp 19.1 전송 미지원). 기기마다 `aam omp-bridge connect`로 확장을 갱신하고 `omp models refresh`로 캐시를 바꾼 뒤 새 대화에서 확인한다. 갱신 전 `reasoning: false` 캐시는 새 확장이 메모리에서 보정한다. omp 19.1의 단수 `--model <id>:high`는 확장 등록 전에 거절될 수 있어 인쇄 모드 검증은 `--models ojak-codex/gpt-6.3-astra:high`를 쓴다.

## HTTP
| Listener / 경로 | 인증 |
|---|---|
| 공개 `127.0.0.1:4020` · `GET /healthz` | 없음 |
| 공개 `127.0.0.1:4020` · `GET /v1/models`, `GET /v1/providers`, `GET /v1/admission`, `POST /v1/pi/stream` | `Bearer <AAM_HOME/bridge.token>`, 꺼져 있으면 503 |
| 내부 `127.0.0.1:<OS 할당 포트>` · `/native/<account-id>/v1/*` | 별도 `bridge-native.token`. 공개 토큰으로 인증 정보 조회 불가. 매 요청 등록·활성·identity·프로필·원본 CLI 경로 확인 |

네이티브 소스는 omp 18.8.3의 snapshot/ETag/long-poll·refresh·disable·block 규약을 따른다. SSE snapshot은 404로 공식 long-poll fallback을 사용한다. `refresh: "__remote__"`는 원격 갱신 표식이며 실제 refresh token이 아니다. 거절된 access token은 같은 값인 동안 격리하고, 공식 갱신으로 값이 바뀐 경우에만 다시 쓴다.

공개 listener의 `/native` 경로는 404이며 내부 listener로 대신 전달하지 않는다. gateway는 자신을 띄울 때의 내부 포트를 사용하고, 내부 listener가 준비되지 않으면 공개 포트로 대체하지 않는다. 계정 제외·재등록은 캐시가 신선해도 검사하며, 갱신 결과와 long-poll 응답을 내보내기 전에 최신 DB 연결을 다시 확인한다.

### 인증 갱신과 연결 예산
- 공식 CLI·키체인·DB·소켓 I/O 중에는 인증 상태 mutex를 잡지 않는다. 같은 Source의 동시 갱신은 성공·실패 결과를 공유하며, 실패 후 3초 동안 같은 실패를 재사용한다. 프로필 경로는 등록 때의 canonical 경로를 유지하며, Source를 재생성해도 같은 프로필 worker를 겹쳐 띄우지 않는다.
- 전역 슬롯 대기 중 합류한 요청은 해당 갱신이 먼저 완료되어도 결과를 공유한다. Source는 마지막 job을 하나 보존하고 합류 직전 job과 구별한다. 완료 후 새로 들어온 강제 갱신은 이전 결과를 재사용하지 않으며, 일반 조회 결과가 강제 갱신을 대신하지 않는다.
- 인증 worker는 전역 최대 4개다. 소스마다 전역 슬롯 대기자는 하나이며 FIFO로 최대 10초(요청 마감 이내) 기다린다. 만료·취소된 요청은 새 worker를 시작하지 않는다. 시작한 worker의 전후 identity 검사·키체인·공식 CLI 갱신에는 같은 20초 deadline을 전달한다. 대기자 취소·요청 마감은 이미 공유 중인 worker를 취소하지 않는다. OS 동기 작업이 남으면 프로필 점유·permit을 유지하고 늦은 결과를 버려 시간 초과 뒤 중복 갱신을 막는다.
- 헤더 수신은 30초, 모델 대기 뒤 본문 수신은 별도 30초다. native 요청은 헤더 수신부터 합계 45초, long-poll은 그 안에서 최대 25초다. 정상 TCP write-half-close는 취소가 아니며 reset 등 명백한 오류는 대기만 중단한다. 모델 SSE에는 전체 마감을 적용하지 않고 기존 upstream 300초 idle timeout을 유지한다.
- `AAM_BRIDGE_MAX_CONNECTIONS`는 전체 상한(64–512, 기본 256)이다. native 프로필 수 `P`에 따라 짧은 내부 요청은 `min(P + 4, 16)`, long-poll은 `min(2P, 24)`를 예약한다. 공개 몫 `U`에서는 제어용 `max(8, U/16)`과 대기용 `max(4, U/8)`을 빼고 모델 스트림을 받는다. 상한은 초당 요청 수가 아니라 열린 연결 수이며 기존 스트림은 끊지 않는다.
- accept·인증 전에는 기다리지 않는다. 인증된 모델 요청만 FIFO에서 `AAM_BRIDGE_MODEL_WAIT_MS`(0–120000ms, 기본 20000ms)까지 기다리고, 자리를 얻기 전 본문을 읽지 않는다. 대기열 가득 참은 `BRIDGE_BUSY`, 대기 만료는 `BRIDGE_QUEUE_TIMEOUT`(HTTP 503)이다. 새 모델 요청의 upstream 재전송을 추가하지 않는다.
- 요청당 본문 상한은 64 MiB다. `AAM_BRIDGE_BODY_BUDGET_MB`(512–8192 MiB, 기본 2048 MiB)는 선언 길이의 8배를 예약하는 가중 본문 예산이며 JSON 파싱까지 포함한 실제 RSS의 엄밀한 상한은 아니다. 예산 부족도 모델 대기 한도 내에서 기다린다. 원본 바이트와 파싱 객체가 해제된 뒤에만 gateway로 보낼 본문 길이로 예약을 줄이고, 연결 종료·오류·취소 시 RAII로 반환한다. 환경 변수는 서비스 시작 때 읽는다.
- 내부 연결 혼잡은 `AUTH_BROKER_BUSY`, 인증 갱신은 `AUTH_REFRESH_BUSY` / `AUTH_REFRESH_TIMEOUT` / `AUTH_REFRESH_UNAVAILABLE`로 구분한다. 공식 Claude `/usage`의 `is_error`는 로그인 폐기가 확인되지 않은 `NATIVE_AUTH_UNAVAILABLE`(503), 예상과 다른 실제 추론은 `NATIVE_REFRESH_UNEXPECTED`로 차단한다. 복구 시각을 모르면 `Retry-After`를 만들지 않으며 혼잡을 한도·속도 제한 차단으로 기록하지 않는다.
- 같은 binding의 기존 gateway는 명시적으로 분류한 일시 실패로 종료하지 않는다. 계정 제외·로그인 거절·identity/프로필/인증 덮어쓰기 충돌·자격 증명 형식 오류는 계속 차단한다. 계정 scan의 일시적인 프로세스 장애도 검증된 binding만 보존하고 한도는 stale로 표시한다.
- `bridge.status`는 `connections`(lane별 수·상한·거절·listener/port), `connections.modelQueue`(대기·만료·본문 예약), `authRefresh`(active/waiting/limit), `nativeAuth[]`(익명 accountKey, 현재 단계·경과 시간, 마지막 실패 코드·단계·소요 시간, 실패·회복 횟수)를 제공한다. 단계는 실제 binding·identity·인증 환경·credential 읽기·CLI 갱신·재검증 경계에서 기록한다.
- `bridge/native outcome=auth-failure`와 `outcome=auth-recovered` 로그는 익명 키·공급자·코드·단계·시간만 남긴다. 같은 실패의 반복 로그는 억제하고 회복 때 한 번 기록한다. `outcome=`이며 `->`가 없으므로 기존 데스크톱 사용량 파서는 이 줄을 제외한다. 토큰·이메일·프로필 경로·프롬프트·CLI 원문 출력은 넣지 않는다.
- `aam-accounts.js`는 연결 거절 뒤 `/healthz`도 거절되는 경우에만 서비스 장애를 알린다. 별도의 durable admission 전송이 미전송 대기를 처리하며, 전송 결과가 불확실한 실패는 omp의 자동 재시도·fallback 대상에서 제외한다.
- `bridge.status.resources`는 압박 상태(`unknown/normal/pressure`), 표본 신선도·나이, 시스템 commit 한도·여유, 프로세스 private bytes·working set, 상태 전환·모델 거절 횟수를 제공한다. 신선한 표본이 없으면 메모리 수치는 `null`이다.
- Windows 메모리 압박 때 인증된 새 모델 요청은 대기열 승격·본문 예약 전에 `BRIDGE_RESOURCE_PRESSURE`(HTTP 503, `Retry-After` 없음)로 거절한다. 이미 확보한 스트림·본문 예약, `/healthz`·모델 목록·native 인증 경로는 유지한다. 사용자 사용량 소진으로 기록하거나 처리 중인 요청을 재전송하지 않는다. 임계값과 회복 조건은 [service-core](service-core.md#windows-복구와-런타임-진단)를 따른다.
- 연결 몫을 얻은 요청의 응답 종료는 쓰기 방향만 닫은 뒤 남은 수신 바이트를 32 KiB 고정 버퍼로 버린다. 최대 3초·무수신 250ms·본문 및 헤더 상한으로 제한해, 큰 업로드의 조기 거절이 TCP reset으로 바뀌지 않게 한다. 느리거나 악의적인 송신자는 한도에서 종료하며, 연결 상한에 도달한 accept 경로는 단일 수신 스레드를 붙잡지 않는 기존 짧은 거절 경로를 유지한다.

### 호출 단위 구독 전용 (0.41.0)
- 확장은 요청마다 과금 제한을 정한다(`billingMode`): ① 환경 변수 `OJAK_BILLING`(지원 값 `subscription-only`만, 그 밖의 값은 보내지 않고 `BRIDGE_ADMISSION_STOPPED`) ② 없으면 `AAM_HOME/billing-scopes.json`(`{"version":1,"subscriptionOnly":["/절대/경로", …]}`)에 omp 프로세스 작업 폴더나 요청 작업 폴더가 들어가면 구독 전용. 파일이 없으면 제한 없음, 읽기·해석 실패나 형식 오류면 구독 전용(fail closed). 경로는 폴더 경계로 비교한다(`/a/pos`는 `/a/pos-other`를 포함하지 않는다).
- 제한이 있으면 `GET /v1/admission`의 `billing` 목록에 그 값이 있을 때만 POST한다. 목록이 없는 오래된 서비스면 POST 0회로 멈춘다. POST에는 `X-Ojak-Billing`을 싣는다.
- 브릿지(`bridge.rs` `stream`)는 본문을 읽기 전에 헤더를 검사한다. 모르는 값은 `BRIDGE_BILLING_UNSUPPORTED`(400). `subscription-only`면 매 시도(한도 응답 뒤 다음 후보 포함)마다 `restrict_to_subscription`이 후보를 거른다: 구독 계정이고, 요청 모델에 걸리는 한도가 하나 이상 있으며, 그 한도가 모두 사용률을 알고 관측이 신선(정책 `staleAfterSeconds`)하고, 여유가 `max(안전 여유량, 5%)` 넘게 남은 계정만 남긴다. 크레딧·추가 사용량 fallback, 크레딧·API 병행, 선제 API, 기기·허브 API 키는 모두 닫힌다. 진행 중 대화가 크레딧 계정에 붙어 있어도 쓰지 않는다. 남는 후보가 없으면 어떤 gateway·허브에도 보내지 않고 `BRIDGE_SUBSCRIPTION_ONLY_UNAVAILABLE`(409, `submitted:false`)로 거절하고 `bridge/billing … outcome=refused` 줄을 남긴다.
- 시험 판정 `X-Ojak-Dry-Run: 1`: 같은 선택을 하되 보내지 않는다. 고른 경로(`subscription`·`reserve`·`credit`·`api`)와 익명 계정 키를 200으로 돌려주고, 세션 고정을 남기지 않으며, `bridge/dry-run … outcome=decided` 줄을 남긴다. 보낼 곳이 없으면 409. 모델 호출 없이 실제 설치본의 판정을 확인하는 용도다.
- 한계: 공급자가 한 요청 도중 한도를 넘겨 자체적으로 크레딧·추가 사용량을 쓰는 것은 막지 못한다(여유 기준으로 줄일 뿐이다). 이 제한은 omp `ojak-*` 경로에만 있다. `aam run`·`claude`/`codex` shim 경로, omp 원래 공급자(broker) 경로, 오래된 확장(이 헤더를 모름)에는 적용되지 않는다.

### 작업 보존과 실행 전 대기 (0.12.0)
- **원본 omp에서도 동작한다(0.31.0).** 확장은 첫 세션에서 호스트가 작업 보존 API(`ctx.persistSession`)를 주는지 보고 둘 중 하나로 동작한다. `aam omp-bridge connect`와 확장 갱신은 omp 버전을 검사하지 않는다(`OMP_ADMISSION_CLIENT_REQUIRED`와 manifest의 `admissionContract` 사전 점검을 없앴다).
  - **원본 omp 교체 따라가기(0.38.1).** 원본은 `omp update`로 Ojak 밖에서 바뀌므로, `Bridge::tick`이 매번 `follow_omp_replacement`로 `native_omp()`의 정체(`OmpStamp`: 정규 경로·크기·수정 시각)를 본다. 처음 본 값은 기록만 하고, 바뀌었고 떠 있는 gateway가 있으며 파일이 5초 이상 그대로면 `restart_gateways`(진행 중인 모델 요청이 있으면 `BRIDGE_BUSY`로 거절되어 다음 tick에 다시 시도)로 다시 띄운다. 판정은 `omp_restart_due`.
  - **Ojak 수정본(`-ojak.N`)**: 아래의 작업 보존(`ojak.admission.v1` 기록·stable-storage fence·재시작 뒤 자동 재개·`/ojak-resume`·`before_subagent_admission`)이 모두 동작한다.
  - **원본 omp**: 실행 전 대기와 명시적 미전송 응답 뒤 재대기는 같다. 대화 기록에 표식을 남기지 않으므로 omp를 재시작하면 대기 중이던 입력은 자동으로 이어지지 않고, 15분 대기 한도에 닿으면 같은 메시지를 다시 보내야 한다(`/ojak-resume`은 재개할 것이 없다고 답한다). 하위 agent 생성 전 대기 hook은 원본에 없어 불리지 않는다.
  - **원본에서의 재전송 차단**: 수정본은 `BRIDGE_EXECUTION_UNKNOWN` 오류 코드로 재시도·모델 fallback을 막는다. 원본 omp는 이 코드를 모르고 오류 분류 번호·HTTP 상태로 정하므로, 결과를 모르는 요청의 오류에서 HTTP 상태를 지우고 원본의 "취소됨" 분류(`@oh-my-pi/pi-ai/error`의 `create(Flag.Abort)`)를 붙인다. 원본 19.4.0에서 응답 도중 끊김·HTTP 502·출력 전 529 오류 이벤트를 `retry.modelFallback` 켬/끔 양쪽으로 재현해 주 대화 POST가 1회임을 확인했다(분류를 붙이지 않으면 529는 11회 재전송, fallback 켬에서는 다른 모델로 1회 더 나갔다). 원본의 분류 규칙이 바뀌면 이 보장은 다시 확인해야 한다.
- 수정본 소스는 `integrations/client-forks/manifest.json`에 고정돼 있고 `node scripts/prepare-client-forks.mjs <새 디렉터리>`로 재현한다. 작업 보존이 필요한 사용자를 위한 선택 사항이다.
- 확장은 Ojak 모델을 `ojak-durable-native` API로 등록하고, 준비 상태를 확인한 뒤에만 원래 pi-native 직렬화·전송을 시작한다. 수정본의 기본 요청은 현재 `providerSessionId` 소유권과 `persistSession()` stable-storage fence가 필수다. 명시적 ephemeral 보조 호출과 원본 omp의 요청은 주 대화 journal을 수정하지 않는다.
- `GET /v1/admission`은 `{version:1,ready,reason,poll_after_ms,resources}`를 반환한다. 준비 상태는 자리 예약이 아니며 최종 HTTP FIFO·본문 예산을 계속 적용한다. 모델 POST의 `X-Ojak-Admission: 1`이 없으면 `BRIDGE_CLIENT_UPGRADE_REQUIRED`로 전달 전에 거절한다(이 헤더는 확장이 붙이므로 오래된 확장만 걸린다).
- omp 19.2부터 pi-native 요청 본문의 `options`에는 gateway가 받는 값만 실려 `model`·`cwd`가 빠진다. 확장이 `X-Ojak-Turn: 1`(대화 요청)과 `X-Ojak-Cwd`(`encodeURIComponent`한 작업 폴더)로 따로 알리고, 브릿지는 본문 값이 없을 때 이 헤더로 세션 고정 생성 여부와 프로젝트 표시를 정한다. 헤더가 없는 오래된 확장은 본문 값만 쓴다.
- omp는 실제 입력과 `ojak.admission.v1` marker를 저장한 뒤 최대 15분 기다린다. 프로세스 안의 대기자는 최대 32개, 보존 context 데이터는 보수적 가중치로 256 MiB까지다(실제 RSS 상한 아님). GET 실패는 미전송 대기이며, POST는 명시적인 `admission_wait`·`submitted:false`와 허용 코드가 있을 때만 다시 대기한다. 일반 503·ECONNRESET은 재전송 근거가 아니다.
- 전송 직전에 `submitted`를 fsync하고, 응답 완료를 확인한 뒤 `completed`를 기록한다. 재시작은 같은 세션·분기의 최신 `queued` 작업만 자동 재개한다. 대기 한도에 닿은 `paused`는 `/ojak-resume`으로 명시적으로 재개한다. 취소·전송됨·결과 불명·다른 분기의 작업은 자동 재개하지 않는다. 저장 실패도 전송을 막는다.
- 전송 후 오류에 `stopDetails.type === 'refusal'`이 있으면 공급자의 거절 사유를 표시하고 `rejected`를 기록한다. omp의 `BRIDGE_ADMISSION_STOPPED` 자동 복구 차단 규약을 사용한다. 오류 문구만으로 거절로 분류하지 않는다.
- 서비스 재시작과 omp(0.22.1): 브릿지는 `aam-service` 안에서 중계하므로 서비스를 다시 시작하면 진행 중인 모델 스트림(`bridge.status.connections.public.longActive`)은 끊긴다. 몫을 기다리던 요청(`connections.modelQueue.waiting`)은 서버에 남지 않는다. 앱·`aam service restart`는 이 두 값을 재시작 전에 보여 주고 동의 없이는 재시작하지 않는다(`--force`/확인 창). 재시작 뒤 안내: 전송 전(`queued`) 작업은 omp가 저장해 둔 채 돌아온 서비스로 이어지고, 대기 한도에 닿아 멈춘(`paused`) 작업은 그 omp 세션에서 `/ojak-resume`, 이미 보낸(`submitted`)·결과 불명(`unknown`) 요청은 자동 재전송하지 않으므로 도구가 이미 실행됐을 수 있어 같은 메시지를 그대로 다시 보내지 말고 결과부터 확인한다. 이 값을 보고하지 않는 예전 서비스는 omp 개수를 '알 수 없음'으로 취급해 동의를 요구한다.
- `before_subagent_admission`은 기존 task/eval 스케줄러 안에서, child session·worktree 등 무거운 자원을 만들기 전에 기다린다. Orca도 terminal·structured ACP/Pi 실행 전에 기존 SQLite journal에 의도를 저장하며, 호스트당 32개/4 MiB·동시 시작 1개·시작 간격 2초를 적용한다. 종료는 대기를 보존하고 명시적 취소는 재개하지 않는다.
- Orca 재시작은 기존 소유권·워크스페이스·권한을 다시 확인하고 현재 설정으로 시작 계획을 재구성한다. 저장된 shell 명령이나 환경/토큰을 그대로 실행하지 않는다. 닫힌 소유자는 자동으로 되살리지 않으며 미전송 작업은 화면에서 취소·복사·명시적 재개할 수 있다.
- 첫 structured 시작은 공급자-visible index가 생기기 전에도 workspace tab이 저장될 수 있다. 복구는 실제 tab 소유권으로 판정하고, 아직 공급자 대화를 만들지 않았다면 기존 예약 session/tab을 재사용한다. Orca의 ACP 버전 검사(`OMP_LAUNCH_SPEC.supportsVersion`)는 stable 17.0.5 이상과, 기반 17.0.5 이상인 Ojak 포크 표식 `X.Y.Z-ojak.N`(N≥1, `isOjakForkCliVersionFrom`)을 허용한다. launcher의 `client_meets`와 같은 규칙이라 omp를 재기반해도 Orca를 고치지 않는다. 다른 prerelease(`-rc`·`-beta`)는 허용하지 않는다.

### 수정본 재현과 빌드 범위
- 현재 소스 후보 버전: omp `18.15.0-ojak.1`(upstream `v18.15.0`), Orca `1.5.0-ojak.3`(upstream `v1.4.227`). 패치와 각 upstream MIT 라이선스는 `integrations/client-forks`에 있다. 이 버전 표는 설치·빌드 검증 완료를 뜻하지 않는다.
- omp 18.15 이상 gateway의 `: keepalive` 주석과, 18.18의 canonical 빈 `start`는 응답 성공을 뜻하지 않는다. Anthropic 스트림은 한도 거절 앞에도 준비 `start`를 내보낼 수 있다. 브릿지의 `peek_response`는 완성된 HTTP chunk를 풀고 주석 및 `partial.content=[]`·입출력/캐시/총 토큰 사용량이 모두 0인 단일 `data` 줄의 `start`만 건너뛴다. 다음 첫 완성 프레임이 명시적인 한도 오류이면 다른 계정으로 같은 모델 요청을 넘긴다. 원본 전송 바이트는 보존하며 판정에는 첫 확정 프레임만 쓰므로, 같은 TCP read에 실제 출력과 뒤따르는 오류가 함께 와도 재전송하지 않는다. 불완전·알 수 없는 이벤트나 내용/사용량이 있는 `start`는 건너뛰지 않는다. 64 KiB 선행 읽기 상한과 기존 idle timeout은 유지한다.
- `node scripts/prepare-client-forks.mjs --check`는 패치 해시만 검사한다. `node scripts/prepare-client-forks.mjs <새 디렉터리>`는 공식 tag를 clone하고 commit 일치·`git apply --check` 후 패치를 적용한다. 빌드·설치·기존 checkout 변경은 하지 않는다.
- 일반 `omp update`와 시작 시 업데이트 안내는 Ojak의 **omp 전용 채널**(태그 `omp-vX.Y.Z-ojak.N`, 앱 `latest`와 무관)에서 고른 Release의 **`omp-compatible-v2.json`(schema 2, `minimumOjakService` 포함)과 `omp-v2-*` asset**만 사용한다. `/releases?per_page=30` 한 페이지(4 MiB 제한)에서 태그가 `^omp-v<X.Y.Z-ojak.N>$`이고 게시된 non-draft·non-prerelease이며 manifest `version`이 태그 버전과 같은 릴리스 중 가장 높은 버전(같으면 더 늦게 게시된 것)을 고른다(앱 릴리스는 태그로 걸러지고 `/releases/latest`는 읽지 않는다. 이상한 릴리스는 건너뛰고 최대 5개까지만 manifest를 받아 본다). 동일 릴리스의 두 OS asset 이름·크기·SHA-256과 admission protocol 1을 검사하고, **실행 중인 Ojak 서비스 버전**(`aam status --json`의 `serviceVersion`; PATH의 `aam`, 없으면 `AAM_HOME/bin`·앱 번들 기본 위치)이 `minimumOjakService` 이상일 때만 기존 atomic replacement·버전 검증·rollback으로 설치한다. 서비스 버전을 읽지 못하거나 낮으면 다운로드 전에 `Update Ojak first`로 거절하고 파일을 유지한다(`--check`·`--force`도 같다). 시작 시 안내도 같은 게이트를 통과한 업데이트만 알린다. 구 `omp-compatible.json`(schema 1)·접미사 없는 asset 이름은 읽지 않으며 릴리스에도 싣지 않는다(18.12 업데이터를 실패시켜 낡은 서비스 PC를 지키기 위함). `--canary`·누락된 manifest·네트워크 오류는 실행 파일을 유지하고 이유를 표시하며 upstream 배포판을 대신 설치하지 않는다. 빌드·draft 절차는 [릴리스 정책](../release-policy.md#배포-위치)을 따른다.
- 아직 18.12를 쓰는 사용자는 `aam omp-bridge update-omp [--check] [--force]`로 올린다(`omp_update.rs`). 같은 omp 채널(`/releases?per_page=30`, `omp-v*` 태그 + 태그와 같은 manifest 버전)의 v2 manifest를 읽고 **실행 중 서비스 버전**(`status.read`)이 `minimumOjakService` 이상일 때만 진행한다. 릴리스 URL은 `https://github.com/lapalai/ojak/releases/download/<tag>/` 접두사와 정확히 같아야 하고, 리다이렉트는 `release-assets.githubusercontent.com`(https)만 따른다. 크기·SHA-256이 manifest와 릴리스 메타데이터에 모두 맞을 때만 임시 파일에서 교체한다(백업 → rename). 교체한 파일의 `--version`이 manifest 버전이 아니면 백업으로 되돌린다. Windows 되돌리기는 새 파일을 지우지 않고 업데이터 백업 이름으로 옮긴 뒤 백업을 제자리에 둔다(0.29.2): 그사이 실행된 새 omp가 파일을 쥐고 있어도 되돌릴 수 있고, 옮긴 파일은 다음 교체 때 지운다. 남은 백업 정리부터 교체·검증·되돌리기까지는 대상 옆 잠금 파일(`<omp 파일명>.update.lock`, 지우지 않음)을 쥐고 한다(0.29.3). 같은 대상의 교체가 겹치면 뒤쪽은 기다리지 않고 `OMP_UPDATE_BUSY`로 끝나며 아무것도 바꾸지 않는다. 대상은 `OMP_NATIVE_BIN` 또는 기본 omp 경로의 실제 네이티브 파일이며 스크립트·없는 파일은 거절한다. Windows는 실행 중인 omp가 있어도 교체한다(0.29.1): 실행 중인 exe도 이름은 바꿀 수 있으므로 기존 파일을 백업 이름으로 옮기고 새 파일을 둔다. 이미 뜬 omp는 프로세스를 닫지 않고 이전 파일로 계속 돌며, 지우지 못한 백업은 다음 교체 때 지운다. 지우는 대상은 이 업데이터가 만든 이름(`<omp 파일명>.<ms>.<pid>.<attempt>.bak`, 세 칸 모두 숫자)의 일반 파일뿐이고, 같은 접두사의 사용자 백업(`omp.exe.before-upgrade.bak` 등)은 건드리지 않는다. 교체에 성공하면 `bridge.restartGateways`로 서비스의 gateway를 새 omp로 다시 띄운다. 진행 중이거나 대기 중인 모델 요청이 있으면 서비스는 아무것도 멈추지 않고 `BRIDGE_BUSY`로 거절하며(확인과 닫기는 `Admission::fence_models`의 한 잠금), 그 경우 gateway는 이전 omp로 계속 돈다. 다시 띄우는 동안 온 새 모델 요청은 보내지 않고 재시도 가능한 `BRIDGE_BUSY`(503 `admission_wait`)로 돌려주며, gateway가 모두 돌아오거나 120초가 지나면 다시 받는다. 사용자가 직접 연 omp 세션과 Windows broker는 건드리지 않는다. 출력은 JSON(`outcome: upToDate|wouldUpdate|updated`, 교체했으면 `gateways: restarted|busy|unchanged`)이다.
- omp 릴리스는 `.github/workflows/omp-release.yml`로만 만든다(`omp-v<version>` draft, `--latest=false`, 자동 공개 없음). 같은 워크플로의 `prepare` 작업이 매일 upstream 최신 stable 태그를 `manifest.json` 고정 태그와 비교하고, 더 새로우면 `scripts/update-omp-fork.mjs`가 고정 패치를 새 태그로 3-way 재기반해 `omp-update/<tag>` 브랜치·PR 후보를 만든다(버전 전용 줄은 `scripts/rebrand-omp-version.mjs`가 6개 파일에서만 다시 입힌다). 충돌·신뢰 경계 위반은 파일을 바꾸지 않고 이슈로만 알리며 현재 omp를 유지한다. 후보는 명시적 dispatch로 native Mac·Windows 빌드·테스트(`action: validate`)를 거치지만 실제 바이너리 교체·rollback 검증과 게시는 수동 게이트다. 규칙은 [release-policy](../release-policy.md)를 따른다.
- 각 upstream의 lockfile·native 빌드 전제조건을 따른다. omp 18.15는 Bun `1.4.4` 이상(`packageManager`)이 필요하다. omp의 `packages/coding-agent`에서 `bun run build:native` 후 `bun run build`, Orca에서는 `node config/scripts/run-electron-vite-build.mjs`를 실행한다. Orca의 native addon은 Electron `43.7.5` ABI가 필요하다.
- Windows native 모듈 빌드에는 C++ toolchain과 Python이 필요하다. 긴 checkout/pnpm 경로에서는 MSBuild의 260자 중간 파일 경로 제한을 확인했으므로 짧은 checkout/build 경로를 사용한다. 생성된 `out`은 검증용 번들이며 release installer 검증을 대신하지 않는다.
- 실행 시나리오·테스트 결과·설치하지 않은 범위는 [작업 보존 설계](../specs/2026-10-16-durable-admission.md#검증)에 기록했다. 구형 세션은 새 POST 규약을 제공하지 않으므로 세 수정본을 함께 반영하고 세션 전환 시점을 조율해야 한다.



## 공급자 ID
- 현재: `ojak-claude`→`anthropic`, `ojak-codex`→`openai-codex`, `ojak-antigravity`→`google-antigravity`, `ojak-grok`→`xai-oauth`, `ojak-zai`→`zai` (`bridge.rs:47-53`)
- 이전 `aam-*`는 `LEGACY_ALIASES`(`bridge.rs:55-61`)로 요청만 계속 받는다. 이름을 바꾸기 전 떠 있던 omp 세션용.
- 같은 표가 여러 곳에 있다: `bridge.rs` ALIASES, `aam-accounts.js` PROVIDERS, `aam-observer.js` BRIDGE_PROVIDERS/DIRECT_PROVIDERS, `omp_bridge.rs` OJAK_PROVIDERS/RENAMED, 데스크톱 `state.ts` providerAliases, `ConnectionsView.tsx` bridgeProviderOrder. 하나를 바꾸면 전부 바꾼다.

## 계정 선택 규칙
- 세션 고정: 대화 요청이 처리될 때마다 `last_used`를 갱신하고, 60분(`STICKY_MS`) 동안 대화 요청이 없을 때만 풀린다. 고정은 turn 요청(`options.model` 있음)만 만들고 갱신한다. 보조 요청(`turn == false`)은 `choose()`에 `turn`을 넘겨 같은 세션 고정을 따르게 하며, 아래 이동 규칙도 타지 않는다. 60분은 공급자 캐시 유지 시간을 측정해 정한 값이 아니라 추정치다.
- 캐시 우선: 고정된 대화는 안전 여유량 안쪽이어도 같은 계정에 머문다. 공급자 캐시는 조직(Anthropic은 workspace) 단위로 분리되므로 다른 계정으로 옮기면 캐시를 다시 쌓을 가능성이 높다(계정별 실측은 아직 없음). 해당 모델 한도 소진·차단·gateway 장애로 후보에서 빠질 때 옮긴다. 예외로, 아래 셋을 모두 만족하면 새 선택으로 옮긴다: (a) 고정 계정이 구독 후보(`api_credit` 아님)이고 요청 모델 기준 안전 여유량 안쪽이며 리셋 전 사용(`rush`) 후보가 아님, (b) `roomy` 풀에 다른 구독 후보가 하나 이상 있음, (c) 대화가 `STICKY_MOVE_IDLE_MS`(5분) 이상 쉼. 5분은 공급자 프롬프트 캐시의 기본 유지 시간이라 이만큼 쉰 대화는 옮겨도 따뜻한 캐시를 잃지 않는다. 5분 미만으로 이어지는 대화는 여유량 안쪽이어도 계정을 유지한다.
- 실제 출력 또는 재전송 안전성을 확인할 수 없는 이벤트 뒤에는 계정을 바꾸지 않는다. 검증된 빈 준비 `start`만 나온 뒤 첫 확정 응답이 명시적인 한도 거절이면 그 계정을 차단하고 다른 사용 가능한 계정으로 같은 모델을 요청한다(`retry.modelFallback`과 별개). gateway 연결 자체가 실패해 미전송이 확실할 때도 다른 후보를 시도한다. 헤더·본문 쓰기나 응답 헤더 읽기 실패는 `BRIDGE_EXECUTION_UNKNOWN`으로 끝내며 다른 계정에 재전송하지 않는다.
- 여유량은 새 대화(또는 고정이 풀린 대화)의 순위에만 쓴다. **소프트**: 여유 있는 계정이 없을 때만 여유량 안쪽 계정을 쓴다. 모델 전용 한도도 소진·여유량·소진 속도 판정에 들어간다(`scheduler::applies`).
- 리셋 전 사용(0.22.0, `expiry-balanced`에서만): 안전 여유량 안쪽인 계정도, 요청에 걸리는 가장 빡빡한 긴 주기 한도가 `expiringWindowHours`(기본 48시간, `PaidPolicy.use_before_reset_ms` → `Candidate.use_before_reset_ms`; 다른 모드·API 키는 0=꺼짐) 안에 리셋되고 5시간 한도가 여유량 안쪽이거나 85% 이상이 아니며 소진이 아니면 `choose()`의 `roomy` 풀에 들어가고 `scheduler::use_before_reset`이 돌려준 리셋 시각이 이른 순으로 새 대화를 먼저 받는다(그다음 기존 `weekly_pace`·동시 사용 수 순). 선제 API보다도 먼저다(해당 후보가 풀에 있으면 선제 API 분기를 건너뛴다). 소진·차단·미건강·배정 제외·이미 시도한 계정은 `eligible`에서 이미 빠지므로 이 규칙으로 되살아나지 않고, 유료 fallback도 열리지 않는다. sticky(진행 중 대화)와 수동 배정은 그대로이며, 스마트에서는 규칙이 없다(기존 여유량 규칙). 로그 줄의 `reserve-fallback` 표식은 여전히 "여유량 안쪽 계정으로 보냈다"는 사실만 뜻한다.
- AAM에서 끈 계정은 브릿지에서도 제외된다.
- Claude 한도 응답의 범위는 `quota_response_scope`가 정한다. 응답 당시 신선한 공용 한도 소진이 확인되고 요청 모델 전용 소진 관측은 없으면 공용 차단(`scope:None`)으로 기록한다. 모델 전용 소진도 관측됐거나 범위를 확인하지 못한 경우에는 Sonnet·Opus·Haiku·Fable·Mythos 모델 계열을 유지한다. Sonnet 거절만으로 Opus까지 막지 않는다.
- 차단: quota 30분 / rate limit 60초 또는 버킷 reset까지 (`bridge.rs` `QUOTA_BLOCK_MS`·`RATE_BLOCK_MS`). 관측한 리셋 시각이 있거나 응답이 더 긴 대기(`retry-after-ms` 등)를 알려 주면 그 시각까지 막는다. 둘 다 없어 30분/60초 기본값을 쓴 차단은 `Block.estimate`(Ojak의 추정)로 표시한다. 막힌 시각이 공급자 리셋이 아니라는 뜻이다.
- 한도 차단 뒤 새로 조회한 사용량에서 해당 범위의 한도 회복이 확인되면 주기 감시의 `retain_quota_blocks`가 차단을 해제한다. 공용 차단은 신선한 공용 회복만으로 해제해 API에 고정됐던 세션도 다음 요청부터 구독을 우선할 수 있다. 모델 전용·범위 불명 차단은 공용 잔량만으로 해제하지 않고 해당 모델 회복 또는 차단 종료를 기다린다. 차단 이전 관측·오래된 값·확인 불가·다른 모델의 회복으로는 해제하지 않으며, 요청 속도 제한 차단은 유지한다.
- 모두 못 받을 때(`stream`의 `choose` 실패): 후보마다 `classify`로 이유를 정하고(`Cause`: `Disabled` 배정에서 뺌 / `Down` gateway 중단·15초 unhealthy / `Wait{until,quota,known}` 한도 소진·한도 응답 차단·속도 제한 / `Ready`) `summarize`가 가장 빠른 시각과 `known`(공급자 시각) 여부, 전부 사용량 한도인지(`all_quota`)를 돌려준다. 장애(`Down`)나 시도 안 한 후보(`Ready`)가 하나라도 있으면 `None`이라 429를 만들지 않는다. Claude API 설정 또는 등록 키가 있으면 아래의 `BRIDGE_API_UNAVAILABLE`로 API가 막힌 이유도 함께 알리고, 그 외에는 기존 503/마지막 한도 응답 경로를 쓴다. 배정에서 뺀 계정은 판단에서 뺀다.
- 429 본문(`quota_message`): `type: rate_limit_error`, 한국어 해요체, 제품명 Ojak. 공급자가 알려 준 시각이면 `HH:MM부터 다시 쓸 수 있어요`(다른 날이면 `M월 D일 HH:MM부터`, 지역 시각을 못 구하면 `약 N분/시간 뒤부터`), Ojak의 추정이면 `리셋 시각을 몰라서 약 N분 뒤 다시 확인해 볼게요`, 속도 제한이 섞였으면 한도를 다 썼다고 말하지 않고 `약 N초 뒤 다시 확인해 볼게요`. 다음 행동으로 `/model`과, 지금 gateway가 떠 있는 다른 공급자(`running_alternatives`)의 `ojak-*` ID만 안내한다(없는 공급자는 말하지 않는다). 사용량 한도로 말하는 두 경우에는 끝에 `(usage limit reached)`를 붙인다. omp가 이 영어 문구(`usage.?limit` 정규식, omp 바이너리에서 확인)로 사용량 한도를 판별하기 때문이다. `Retry-After`는 아는 시각까지의 초이며 추정이어도 늘리지 않는다. omp가 `retry.maxDelayMs`(기본 300000ms)보다 긴 대기를 받으면 재시도 없이 멈추는 것은 omp 동작이다.
- 초기화권 우선 배정(0.44.0): `codexAutoReset`이 켜진 기기의 `State.coupons`(계정별 가장 이른 만료)가 허브 목록의 `couponExpiresAt`으로 기기에 전달돼 `Candidate.coupon_expires_at`이 된다. 7일 안에 만료되면 안전 여유량 안쪽까지 새 대화를 먼저 받는다. 수동 배정·진행 중 대화가 먼저이고, 5시간 한도 과열이거나 진행 중 대화가 `COUPON_ACTIVE_MAX`(4)개 이상이면 기존 순서로 나눈다.
- Codex 병행 사용(0.40.0, 옵트인, 기본 꺼짐): `codex_credits_parallel`(`use_credits_after_limit`도 켜져 있어야 함)·`codex_api_parallel`(`use_openai_api_after_limit`도 켜져 있어야 함)이 `PaidPolicy.credits_parallel`·`openai_api_parallel`과 `Candidate.parallel`을 연다. `choose`는 한도가 남은 구독 후보가 하나라도 있을 때만 `parallel_pool`(크레딧 계정은 `paid_cover`, API 키는 단가를 아는 모델·월 상한·차단 조건 그대로, 기기 키가 허브 키보다 먼저)을 후보에 더하고, 병행 후보는 여유량(`roomy`)으로 거르지 않으며 쉬었다 와도 다른 계정으로 옮기지 않는다. 병행 후보가 섞인 새 대화는 진행 중인 대화 수 → 계층(구독 0 → 크레딧 1 → API 2) → 기존 순위로 고른다. 구독 후보가 없으면 기존 순서(구독 → 크레딧 → API)다. 비대화형 `codex` 실행(`scheduler`)의 배정은 바꾸지 않는다.
- 추가 과금 경로 fallback(옵트인, `use_credits_after_limit`=openai-codex 크레딧, `use_extra_usage_after_limit`=anthropic 추가 사용량): `choose`는 구독 한도가 남아 쓸 수 있는 후보가 하나도 없고(일시 차단·gateway 장애로 못 쓰는 한도 남은 계정이 있으면 기다린다) 한도 소진만이 이유이며 소진 관측이 신선하고(`stale_after_seconds`, 리셋 시각이 남음) 모델 전용 한도가 아닌 후보 중 `Candidate.paid_fallback`(정책이 켜져 있고 같은 계정의 신선한 관측이 그 경로를 명시)이 있는 계정만 고른다. 요청마다 새로 계산하므로 한도가 리셋·회복되면 다음 요청부터 구독 계정이 이기고, 그 계정에 붙어 있던 세션 고정은 eligible에서 빠지는 즉시 풀린다. 크레딧 계정이라는 이유로 고정을 예외 취급하지 않는다. 두 옵트인이 모두 꺼져 있으면(기본) 선택은 바뀌지 않는다. 한계: Ojak은 자신이 라우팅하는 새 요청만 통제한다. 이미 시작된 스트림이나 직접 실행 중인 공식 CLI 세션의 과금 전환은 공급자가 정한다. omp 사용량 보고는 Codex 크레딧을 싣지 않으므로(`resetCredits`는 리셋권으로 다른 기능) openai-codex 크레딧 데이터는 공식 Codex CLI 프로필(`account/rateLimits/read`)이 있는 계정에서만 온다.
- 크레딧·추가 사용량 스위치는 **사용 현황 → 크레딧·추가 사용량 설정**에 항상 표시한다(접힌 계정 고르기 메뉴 밖). Codex 공식 관측의 `ordinaryUsageAllowed`가 참이 아니면 동의 스위치만으로 과금 경로를 열지 않는다. 현재의 공급자 허용 여부를 최근 확인하지 못했으면 미확인으로 표시한다.
- 같은 native 도구·identity를 다른 프로필로 명시 등록하면 `ACCOUNT_ALREADY_CONNECTED`로 거절한다. 같은 프로필 재등록은 기존 규칙대로 처리하며, 다른 workspace identity·다른 도구는 허용한다. 이미 저장된 중복 프로필은 삭제하지 않고 동일 로그인·한도 공유로 표시한다.

### Claude API 크레딧 키 (0.18.0, `bridge_api_key.rs`, [스펙](../specs/2026-10-30-api-credit-fallback.md))
- 키 계정(`tool:"api"`, 켜져 있고 `authenticated`)마다 `("anthropic","apikey:<12hex>")` gateway를 띄운다(`sync`의 `Gateway.api_credit`). pool 파일에는 anthropic identity를 넣지 않는다. 0.27.2부터 실행 중인 Claude API gateway도 `ojak-claude` 진입점 등록 근거로 인정한다. 구독 OAuth 로그인으로 세지는 않으며, 실제 API 전환 허용·기간·상한은 요청마다 별도로 검사한다.
- 내부 listener `/native/<accountId>`가 `{"type":"api_key","key":…}` snapshot을 낸다(`ApiKeySource`, 키는 OS 보안 저장소 `load_key`: macOS Keychain·Windows Credential Manager). 키가 바뀌지 않으므로 refresh·disable·block은 no-op이다. 키를 내주기 직전 `validate`가 계정·`identity_key`를 확인하고 `aam_adapters::check_api_credit_env()`로 서비스 환경의 인증·엔드포인트 재정의를 다시 본다. gateway spawn 전(`spawn_gateway`)에도 같은 검사를 하며 걸리면 spawn·키 제공 없이 `AUTH_OVERRIDE_CONFLICT`로 멈춘다(환경을 지우고 진행하지 않음).
- `choose()` 순서: ① 일반 구독 후보 ② 구독 쪽 Codex 크레딧·Claude extra usage ③ API 키. Claude API는 활성 구독이 없거나(모두 사용 중지·API만 등록), 활성 구독 전부가 건강하고 요청 모델에 적용되는 신선한 소진 관측 또는 아직 유효한 한도 응답 차단을 가진 경우 허용한다. 모델 전용 소진도 독립 API 키의 전환 근거이며, 기존 구독 extra usage의 `paid_cover` 조건은 유지한다. API 키는 healthy·enabled·미차단·미시도·월 상한 미만·유효한 허용 기간·단가를 아는 모델이어야 하고, 옵트인이 꺼지면 후보에서 제외된다. 활성 공식 Claude 계정이 gateway 목록에서 사라진 인증·연결 장애도 전환을 막는다. API에 sticky가 있어도 구독이 회복되면 다음 요청부터 구독을 우선한다(별도 소비 균형 선제 사용 규칙은 유지).
- 한도 응답 판정은 기존 `Limit.quota`를 따른다(사용량 한도 문구 또는 1시간 초과 재시도 대기를 소진으로 분류하는 휴리스틱). 단기 속도 제한, 인증 오류, 과부하, 통신 실패는 API 전환 근거가 아니다. 한도 응답은 차단 종료까지 유효하고, 요청 모델과 무관한 범위·미래 관측·만료된 차단은 근거로 쓰지 않는다. 출력 뒤 오류와 실행 여부 불확실은 재전송하지 않는다.
- API 불가 안내: `BRIDGE_API_UNAVAILABLE`(HTTP 409, `retryable:false`)의 `reasons`에 옵트인 꺼짐·미등록·사용 중지·인증 필요·기간 시작 전/만료·예산 소진·월 상한·gateway 불가·키 차단·구독 소진 미확인을 구분한다. 계정 이름·키·공급자 오류 원문은 넣지 않고, 확인한 구독 대기 시각은 `subscriptionResetAt`으로 보존한다. API 허용 기간은 자동 연장하지 않는다.
- 이 변경은 omp의 Claude 브릿지에 적용한다. 비대화형 `claude -p`와 OpenAI API 전환의 기존 소진 조건은 유지하며, 설정 설명에도 차이를 표시한다.
- 응답은 그대로 중계하며 `UsageScanner`(HTTP chunked 직접 해석, 종료 이벤트 `done`/`error`의 `usage`만 추출, 뒤쪽 `TAIL_CAP` 128 KiB 유지·버퍼 최대 256 KiB)로 입력·출력·캐시 토큰을 읽어 `api_credit::cost_usd`로 금액을 계산하고 `record_api_usage` → `store::record_api_credit`에 누적한다. usage를 못 읽거나 단가를 모르면 `unmetered_requests`만 올린다. 프롬프트는 저장하지 않는다.
- 응답 처리: 키 거절(401 `authentication_error`, `api_key::rejected`)은 계정을 `auth-required`로 바꾸고(`mark_auth_required`) 30분 차단한다. `credit balance` 오류(`api_key::credit_exhausted`)는 `next_period_start`(다음 달 1일 UTC)까지 그 키를 막는다. 두 경우 모두 소진된 구독으로 되돌아가지 않고, 구독이 회복되면 다음 요청의 `choose`가 구독을 고른다. 잔액 소진 차단(사유 `CREDIT_EXHAUSTED_REASON`)은 사용자가 그 키의 크레딧 금액·기간을 확인해 저장하면(`policy.update`의 `apiCreditGrant` → `Bridge::credit_confirmed(accountIds)`) 그 키에 한해 풀린다(0.28.0). 크레딧은 구독 결제 주기에 다시 들어오므로 다음 달 1일 전에 새 기간이 시작될 수 있기 때문이다. 시간 경과·사용량 조회로는 풀지 않고, 키 거절·속도 제한·다른 키의 차단도 그대로다. 잔액이 여전히 없으면 다음 응답이 다시 막는다.
- 월 상한(0.23.1): Claude API 후보는 각 계정의 이번 달 추정 사용액을 `apiCreditMonthlyLimitUsd`와 비교한다. 다른 키와 삭제한 키의 합계는 이 계정의 상한을 소모하지 않는다. 같은 조직의 크레딧 풀 잔액·만료 제한은 별도로 함께 적용한다. OpenAI는 기존 공급자 합산 상한을 유지한다. `stream()`은 계정·정책·원장을 `State.known`에도 함께 보관한다.
- 소비 균형·선제 사용(0.20.0): `PaidPolicy`가 `balanced_mode`(모드가 `expiry-balanced`)·`balance`(모드+`balanceApiCredit`+`useApiCreditAfterLimit`)·`grant: GrantTerms`·`ledger: ApiLedger`를 담고, `stream()`이 정책·원장을 한 번에 읽어 `State.known`에 같이 보관한다(`known`은 `(accounts, reserve, pins, PaidPolicy)`). 저장소를 못 읽어 마지막 값을 쓸 때는 `balance:false`로 바꿔 **선제 사용만** 막는다(구독 선택은 그대로). `candidates()`는 허용 기간이 있으면 `active`일 때만 키를 `enabled`로 올리고(기존 한도 뒤 fallback도 같은 게이트), `Candidate.proactive: Option<Proactive{pace,remaining_usd}>`는 소비 균형+옵트인+`active`+미확인 요청 0+키 사용 가능일 때만 채운다. `Candidate.balanced`는 모드 표시다.
- `choose()`의 소비 균형(새 대화만): ① sticky는 `eligible`(+`proactive`) 안에서만 유지하므로 진행 중 대화는 같은 계정에 남고, 선제 사용이 닫히면(만료·소진·미확인·월 상한) 그 대화도 구독으로 옮긴다. ② 수동 배정 `pinned`가 새 대화에서 먼저다. ③ 선제 API는 `pace >= 1`이고 가장 앞선 구독 pace보다 크며(`weekly_pace` = `남은 비율 ÷ (리셋까지 시간/168h)`, 긴 주기 한도 중 가장 빡빡한 값, 구독에 한도 관측이 없으면 비교 불가라 제외) 단가를 아는 모델(`api_credit::priced`)이고 `remaining_usd >= PROACTIVE_MIN_REMAINING_USD($5) × (진행 중 API 대화 수 + 1)`일 때만 구독을 이긴다. 진행 중 API 대화 수는 `ACTIVE_MS`(15분) 안에 그 키에 붙은 sticky 수다. ④ 나머지는 구독끼리 `weekly_pace` 내림차순 → 동시 사용 수 순으로 고른다(`balanced`가 아닐 때의 `weekly_drain` 순서는 그대로). 구독이 소진된 뒤 기존 fallback(`api_credit_pool`)은 소비 균형에서도 그대로다.
- 여러 기기 분배(0.46.0): `exchange_load`가 진행 중(15분) 구독 대화 수를 10초마다(없으면 30초마다) 허브와 주고받아 `State::elsewhere`에 둔다(75초 뒤 버림, 예전 허브의 404·연결 실패는 무시). `choose()`는 구독 계정끼리 비교할 때만 `Candidate::elsewhere`를 더한다. 병행 과금(크레딧·API)과 초기화권 상한은 이 기기 대화만 센다. API 키에는 다른 기기의 수가 없어 섞으면 유료 쪽으로 샌다. 소비 균형의 pace 비교는 `min(pace, 4) ÷ (대화 수 + 1)`이다.
- 한계: 입장 때 예산을 예약하지 않고 응답이 끝난 뒤 `record_api_usage`가 합산 원장에 더하므로 동시 요청이 한 번에 통과하면 허용 기간 예산을 넘길 수 있다. 위 $5 예약은 보수적 휴리스틱일 뿐 하드 상한이 아니다.
- OpenAI 크레딧 풀(0.28.0): 풀에 든 OpenAI 키(`openai|openai-apikey:<12hex>` gateway)도 `candidates()`에서 그 풀이 `active`일 때만 열리고, `PaidPolicy.openai_balance`(모드+`balanceApiCredit`+`useOpenaiApiAfterLimit`)가 켜져 있으면 `Candidate.proactive`를 채워 새 `openai-codex` 대화를 구독보다 먼저 받을 수 있다. `choose()`의 선제 후보는 요청 공급자에 대응하는 키 접두(`anthropic|`·`openai|`)로 걸러 공급자를 섞지 않는다. 풀에 든 OpenAI 키는 월 상한·이번 달 미계량을 보지 않고 풀의 확인한 잔액·만료일만 따른다(0.43.2, `GrantView::openai_open`; 풀에서 생긴 미계량은 건당 5달러로 예약). 풀 밖 키는 모든 OpenAI 키 합계의 월 상한과 미계량으로 닫힌다. 응답 사용액은 입장 때의 풀 원장에 쌓는다(`record_api_credit`이 공급자와 무관하게 풀에 더한다). 구독에 딸려온 크레딧이 바닥난 응답(429 `credit_balance_exhausted`)도 `api_key::credit_exhausted`로 분류한다. 저장소를 못 읽어 마지막 값을 쓸 때는 `balance`·`openai_balance`를 모두 끈다.

## 연결 흐름
1. `aam omp-broker connect`가 먼저 필요(`BROKER_REQUIRED`). broker는 `~/.omp/agent/config.yml` 관리 블록을 사용한다. omp가 설정을 다시 써서 마커가 사라져도 최상위 `auth:` 아래 `broker.url`이 Ojak 주소면 연결로 본다(`applied_block`). 사용자가 같은 `auth:`에 넣은 다른 값(`unpausedProviders` 등)은 `broker` 앞·뒤 어디에 있어도 되고, `aam omp-broker disconnect`는 `broker` 두 줄만 지워 그 값과 `auth:`를 남긴다(0.29.4). 다른 값이 없을 때만 `auth:`까지 지운다. `broker`에 `url` 말고 다른 값이 있으면 Ojak 것으로 보지 않는다. macOS는 LaunchAgent `ai.aam.omp-broker`로 감독한다. Windows는 `omp-broker-service.json`에 검증된 omp 경로를 기록하고 로그인 때 뜨는 `aam-service`가 창 없이 broker를 띄워 감시한다(작업 스케줄러·`conhost --headless`는 서명 없는 바이너리에서 백신 행위 탐지를 불러 쓰지 않는다). 이전 버전이 만든 앱 소유 작업은 정의 hash가 소유 기록과 같을 때만 한 번 지우고, 다르거나 지울 수 없으면 `BROKER_AGENT_CONFLICT`로 멈춘다. 첫 기동은 최대 90초 걸릴 수 있고, 터미널에서는 진행을 보여 준다.
2. `bridge.json {enabled:true}` 쓰기. 등록된 Claude·Codex 공식 로그인과 omp의 원래 공급자 로그인이 모두 없을 때만 `BRIDGE_NOT_READY`로 바로 끝난다. 이미 공식 CLI에 로그인한 사용자에게 omp 중복 로그인을 요구하지 않는다. 계정은 있는데 gateway가 아직 뜨는 중이면 최대 30초 동안 healthz·gateway·token을 기다린다.
3. 확장 설치 → `enabledModels`에 `ojak-*/*` 추가(목록이 비어 있지 않을 때만) → `modelRoles`의 `aam-*` 참조를 `ojak-*`로 변경. Ojak 로그인은 연결 때가 아니라 서비스 `sync`(약 60초, gateway가 아직 안 떠 있으면 더 자주)가 맞춘다. 실행 중인 원래 공급자 gateway가 있고 broker에 `ojak-*`가 없으면 브릿지 토큰을 올린다. 이전 `aam-*` 로그인도 새 ID로 맞추고, 있는 자격 증명은 지우지 않는다(`missing_ojak_logins`).
- 설치본 업데이트 후 앱 시작 시 기존 계정·관측 확장만 새 소스로 맞춘다. `extensionInstalled`는 소유권만이 아니라 현재 소스와 일치해야 참이다. 이 유지보수는 해제된 확장을 새로 설치하거나 기존 인증·모델 역할을 바꾸지 않으며, 수정된 사용자 파일은 덮어쓰지 않는다.
- broker snapshot의 `credentials` 배열에서 공급자 존재와 OAuth 계정 identity를 따로 읽는다. `ojak-*` 자격 증명의 `identityKey`는 null일 수 있으므로, identity가 없다는 이유로 공급자를 누락하거나 매 sync마다 같은 로그인을 다시 등록하지 않는다. 잘못된 snapshot 형식은 빈 계정 목록으로 처리하지 않고 기존 gateway를 유지한다.
- 공급자 계정이 어느 인증 소스에도 없고 후보 gateway도 없으면 `401 / UPSTREAM_AUTH_REQUIRED`를 돌려준다. 안내 문구는 공급자별이다(`auth_required_message`): `anthropic`만 Claude API 전환 설정을 함께 언급하고, 다른 공급자는 로그인 확인만 안내한다. 공식 CLI의 인증 실패·계정 변경·배정 꺼짐·키체인 잠금·파일 접근 오류는 별도 코드와 해결 행동으로 구분한다. 최초 조회 전·gateway 장애·한도 소진을 미로그인으로 단정하지 않는다.
- 오류 본문은 `{error:{type,message,code?}}` 형식이다. omp의 pi-native 처리기가 메시지만 읽을 수 있어 advisor·judge 경고에 JSON 전체가 노출되지 않는다. 인증·연결 오류는 요청한 omp 화면과 Ojak 연결 화면에 표시한다. OS 알림은 기존 한도 리셋 전 알림만 사용하며 인증 실패마다 중복 알림을 보내지 않는다.
- JS `JSON.stringify`가 보존하는 단독 UTF-16 surrogate escape는 Rust 문자열로 표현할 수 없다. 최초 파싱 실패 시에만 JSON 문자열 내부의 단독 surrogate를 `U+FFFD`로 치환해 재파싱한다. 정상 문자 쌍·이스케이프된 리터럴 백슬래시·나머지 필드는 보존하며 원본 세션 파일은 수정하지 않는다. 정상 요청에는 추가 순회·복사가 없고 네트워크 재전송도 없다.
- 복구 뒤에도 JSON 파싱이 실패하면 `BRIDGE_INVALID_JSON`(HTTP 400, `submitted=false`, `retryable=false`)이다. `category`(Eof/Syntax/Data/Io), `line`, `column`, `declaredLength`(없거나 숫자가 아니면 null), `receivedLength`만 제공한다.
- 종료 화면의 최근 15분 omp 사용 안내와 관리 CLI 세션 보호는 별개다. `PREPARED/STARTING/ACTIVE/SUSPECT/ORPHANED`는 사용 중지를 막고, 종료 확인 전까지 슬롯을 유지한다. UI는 사용 중지 버튼을 비활성화하고 해당 터미널 종료 또는 `앱만 종료`를 안내한다.
- **모델 설정 점검(0.14.0):** 연결 → omp → `모델 설정 점검`은 `aam omp-bridge check-models`를 명시적으로 실행한다. `omp config get retry.modelFallback|retry.fallbackChains --json`과 `omp models --kind all --json`을 읽어 `{modelFallback,unknownSources}`를 반환한다. 역할 키(사용자 역할 포함)는 모델 id로 검사하지 않고, `provider/*`·`provider/prefix/*`는 같은 공급자의 id 접두어로 검사한다. 누락 모델을 나열하고 자동 fallback이 꺼진 경우에도 시작 경고가 날 수 있음을 안내한다. 대상 fallback 배열·역할에 배정한 모델까지 검증하는 기능은 아니며, 카탈로그가 비거나 조회에 실패하면 `OMP_MODELS_UNAVAILABLE`로 알린다. 기존 5초 상태 폴링에는 모델 조회를 추가하지 않으며 인증·설정·실행 중인 서비스는 변경하지 않는다.

### 기기 허브 연결 (0.32.0, [hub](hub.md), [스펙](../specs/2026-11-30-linux-and-device-hub.md))
- 허브 기기: RPC `hub.accounts`(`bridge::hub_accounts_or_empty`)가 `{nativePort, accounts:[{id,provider,identityKey,accountKey,email,auth}], apiAccounts:[{id,provider,accountKey}]}`를 돌려준다. `email`은 identity에서 뽑은 표시용 값(`parse_identity`), `auth`는 계정의 `native::Source::auth_status().state`(`ok`·`unknown`·`failing`) 그대로다. `accounts`는 내부 listener가 access token을 내주는 공식 CLI 계정(`native_sources`)뿐이다. API 키 계정(`api_sources`)은 여기에 넣지 않고 `apiAccounts`에만 둔다(아래 "허브 API 키 중계", 0.37.0). 브릿지가 꺼져 있거나 내부 listener가 없으면 `nativePort: 0`·빈 목록이다. `aam-hub`만 이 RPC를 쓴다(허브는 `auth`를 `/hub/v1/accounts`에 그대로 싣는다).
- 다른 기기: `AAM_HOME/hub-client.json`(`aam hub join`이 쓴다)이 있으면 sync마다 `GET <허브>/hub/v1/accounts`를 조회해(`bridge_hub.rs::hub_accounts`) 허브 계정을 gateway로 더한다. **허브가 먼저다(0.36.0).** 같은 `(공급자, identity)`가 이 기기의 omp broker 로그인이나 공식 CLI 프로필에도 있으면 허브 것을 쓰고, 이 기기 로그인은 쉬게 둔다(아래 "허브 우선과 로컬 대체"). 허브 주소·기기 ID·계정이 바뀌면 그 gateway를 다시 띄운다.
- **허브 조회 상태·계정 끄기(앱 화면용).** sync의 허브 단계는 `Bridge::sync_hub`다. 조회마다 마지막 결과(`ok`·`unreachable`·`access-denied`·`unauthorized`)·`checked_at`·`failing_since`를 `State.hub_probe`에 남기고(연결 주소·기기가 바뀌면 이어 붙이지 않고, `hub-client.json`이 없어지면 지운다), 실패 문구와 gateway 유지 규칙은 그대로다.
  - RPC `hub.status`(`bridge::hub_status`): `{role: none|device, host, url, deviceId, joinedAt, state: ok|unreachable|access-denied|unauthorized|pending|inactive, checkedAt, failingSince, accounts:[{accountKey,provider,email,auth,enabled,local,running}]}`. `role`은 `hub-client.json`, `host`는 `hub.json`으로 판정한다. 브릿지가 없거나 꺼져 있으면 `state: "inactive"`, 연결은 있는데 아직 조회 전이면 `pending`이다. `accounts`는 마지막으로 받은 목록(실패 중에도 유지, `unauthorized`면 비움)에서 `ALIASES`에 없는 공급자를 뺀 것이고 `auth`는 허브가 알려 준 값(예전 허브라 없거나 모르는 값이면 `unknown`)이다. `local`은 같은 (공급자, identity)의 gateway가 허브 아닌 원천으로 떠 있는지, `running`은 허브 gateway 프로세스가 떠 있는지다. 기기 키·서비스 토큰은 담지 않는다.
  - RPC `hub.setAccountEnabled {accountKey, enabled}`(`bridge::hub_set_account_enabled`): 서비스 metadata 키 **`hubDisabledAccounts`**(끈 계정의 `account_key` 문자열 목록)에 저장하고 갱신된 `hub.status`를 돌려준다. 끄면 그 허브 gateway를 바로 내리고, 켜면 `synced_at`을 0으로 해 다음 tick에 띄운다. sync는 꺼진 계정을 `desired`에 넣지 않는다. 저장소를 읽지 못하면 아무것도 끄지 않은 것으로 본다. 허브가 알려 준 적 없는 `accountKey`는 `HUB_ACCOUNT_UNKNOWN`(이미 꺼 둔 키는 목록에서 사라졌어도 다시 켤 수 있다).
  - RPC `hub.approvals`(`bridge::hub_approvals_rpc` → `bridge_hub.rs::hub_approvals`)·`hub.approve {code}`(`hub_approve`): 이 기기가 붙은 허브에서 새 기기 승인 요청을 보고 승인한다(`docs/specs/2026-12-01-hub-device-approval.md`). 기존 `hub_request`(기기 키 Bearer + 서비스 토큰 헤더)로 `GET /hub/v1/approvals` → `{claims:[{name,createdAt,expiresAt}]}`(코드는 허브도 주지 않는다), `POST /hub/v1/approvals {code}` → `{name}`을 보낸다. 응답 해석은 `hub_accounts`와 같다(허브 표시가 있는 응답만 허브의 답): 표시 없는 3xx·401·403과 허브의 `HUB_ACCESS_REQUIRED` → `HUB_ACCESS_DENIED`, 표시 있는 401 → `HUB_DEVICE_UNAUTHORIZED`, 404 `HUB_CLAIM_NOT_FOUND`·429 `HUB_CLAIM_LOCKED`·400 `HUB_BAD_REQUEST`는 허브 코드 그대로, 닿지 못함·표시 없는 200·5xx·읽지 못한 본문 → `HUB_UNREACHABLE`, 모양이 틀린 200 → `HUB_RESPONSE_INVALID`, 이 기기가 허브에 안 붙어 있으면 `HUB_NOT_JOINED`(허브에 묻지 않는다). `hub.approve`의 `code`가 6자리 숫자가 아니면 허브로 보내지 않고 `HUB_CLAIM_NOT_FOUND`(허브의 틀린 코드 잠금 횟수를 쓰지 않는다). 허브 기기 자신은 이 RPC가 아니라 `aam-hub approvals|approve`를 쓴다. `rpc` 허용 목록(데스크톱)에도 두 메서드가 들어 있다.
  - `HubClient.joined_at`은 표시용이라 `seen == client` 비교에 들어가지만 파일이 바뀌지 않는 한 같다. `HubAccount.auth`는 gateway 연결 정보(`HubBinding`)에 넣지 않아 로그인 상태가 바뀌어도 gateway를 다시 띄우지 않는다.
- **gateway는 허브에 직접 가지 않는다.** 허브는 Cloudflare Access 뒤에 있어 요청마다 서비스 토큰 헤더가 필요한데 omp gateway는 broker 요청에 헤더를 더할 수 없다. 그래서 허브 gateway의 broker는 이 서비스의 내부 listener `http://127.0.0.1:<nativePort>/hub/<허브 계정 ID>`이고 토큰은 `bridge-native.token`이다(`gateway_broker`). `handle_hub`가 내부 토큰을 확인한 뒤 기기 키(`Authorization`)와 서비스 토큰(`CF-Access-Client-Id`·`-Secret`)을 붙여 `<허브>/hub/v1/native/<계정>/<경로>`로 **한 번** 넘기고 상태·`Content-Type`·`ETag`·본문을 돌려준다(`bridge_hub.rs::relay`). 기기 키와 서비스 토큰은 gateway 프로세스의 환경에 들어가지 않는다. 공개 listener(4020)에는 `/hub/` 경로가 없다.
- long-poll: `GET v1/snapshot?wait=…`은 허브까지 붙잡지 않는다. 서비스가 `wait`(최대 25초)에서 5초를 뺀 만큼 재운 뒤 쿼리 없는 요청 한 번으로 바꿔 보낸다. `If-None-Match`가 없는 첫 요청은 재우지 않는다. 그래서 허브 쪽 변경(토큰 갱신, 한도 차단)은 기기에 최대 20초쯤 늦게 보이고, 허브와 Cloudflare에는 긴 연결이 쌓이지 않는다. 허브 gateway 수는 내부 listener의 long-poll 예약(`set_native_profiles`)에 더한다.
- 허브 주소는 `https://<호스트 이름>[:포트]`만 받는다. 평문 `http://`는 이 기기 안 주소(시험, SSH 포워딩)만 받는다(`aam_protocol::hub::normalize_url`). 기기 키·서비스 토큰에 헤더를 깨는 글자가 있으면 `hub-client.json` 전체를 쓰지 않는다. 허브 요청은 프록시 환경 변수를 쓰지 않고 리다이렉트를 따라가지 않는다.
- **허브가 만든 응답과 Cloudflare가 만든 응답을 구분한다.** 허브의 모든 응답에는 `x-ojak-hub` 헤더가 있다.
  - 계정 목록: 표시 있는 401 → 폐기(`HUB_DEVICE_UNAUTHORIZED`, 허브 gateway를 내림). 표시 없는 401·403·3xx 또는 허브의 403 → Access 거절(`HUB_ACCESS_DENIED`, 받아 둔 연결 유지). 그 밖의 실패·형식 오류·표시 없는 200 → 일시 장애(받아 둔 연결 유지, 형식이 틀린 응답을 빈 목록으로 읽지 않는다). 모두 `bridge.status.error`에 알린다.
  - 중계: 표시 없는 응답과 연결 실패는 gateway에 503으로 돌려준다. Cloudflare의 401·403을 gateway가 "로그인이 거절됐다"로 읽어 자격 증명을 끄는 일을 막는다.
  - `hub-client.json`을 지우면 다음 sync에 gateway를 내리고, 그 전에도 중계는 404로 거절한다.
- access token은 응답 본문으로 서비스를 지나갈 뿐 저장하지 않고, gateway 프로세스의 메모리에만 남는다. 기기에는 허브 계정의 계정 행·사용량 관측이 없으므로 한도 여유를 모른 채 고른다(`account_view`는 빈 버킷·배정 포함으로 본다). 한도 응답을 받으면 기존 차단 규칙이 그대로 적용된다. 단 허브 계정의 한도 차단(`quota`)은 `HUB_QUOTA_RECHECK_MS`(30분)가 지나면 `retain_quota_blocks`가 풀어, 다음 요청 한 번으로 다시 확인한다(0.36.1). 사용량을 볼 수 없어 리셋 예상 시각까지 기다리면 실제로 풀린 뒤에도 며칠 막히기 때문이다. 속도 제한 차단과 이 기기 계정의 차단은 그대로다. 기기 간 합산 배정은 아직 없다.
- `bridge.status.gateways[].source`가 로그인이 있는 곳을 알려 준다: `broker`·`native`·`api`·`hub`.

### 허브 API 키 중계 (0.37.0, [hub](hub.md))
허브(Mac mini)에 등록된 API 키(Anthropic·OpenAI)를 키를 내보내지 않고 다른 기기가 쓴다. 기기에서 구독 한도가 바닥나 "API 크레딧으로 넘어가기"가 일어날 때, 그 기기에 키가 없어도 허브의 키로 요청이 나간다. 모델 요청 본문·응답 스트림은 기기 → Cloudflare → `aam-hub` → 허브 `aam-service` → 허브의 키 gateway → 공급자로 흐른다(프롬프트가 Cloudflare를 지난다). 금액 집계·월 상한·키 거절·잔액 소진 판정의 정본은 허브다. **허브와 기기 모두 0.37.0이어야 동작한다**(어느 한쪽이 0.36.x면 API 계정 0개로 지금처럼 동작한다).
- **허브 서비스.** `hub.accounts` 응답에 `apiAccounts:[{id,provider,accountKey}]`가 더해진다(`bridge::hub_accounts_or_empty`). `accounts`는 그대로 구독 계정뿐이다(예전 기기가 API 계정을 구독 계정으로 읽지 않는다). 대상은 `Bridge::relayable_api`: API 키 gateway가 떠 있고, 허브 정책이 그 공급자의 API 사용을 허용하고(`paid.api`·`paid.openai_api`), `api_key::usable`(월 상한·풀 기간)이 참인 키. 판정은 `candidates()`와 같은 함수 `api_gate`를 쓴다. 키 값·identityKey(지문)·이메일은 어떤 응답에도 넣지 않는다.
- **내부 listener `/relay/<API 키 계정 ID>/<gateway 경로>`**(`Bridge::handle_relay`). `bridge-native.token` Bearer로만 열린다. 계정이 위 조건을 **지금 다시** 만족하고 그 키에 차단이 없어야 한다. 아니면 409 `HUB_API_UNAVAILABLE`. 모델 요청과 같은 admission을 쓴다: 연결 허가를 native 몫에서 공개 몫으로 옮기고(`Permit::into_public`, 몇 분짜리 스트림이 gateway의 long-poll·refresh를 굶기지 않는다), 모델 몫 대기(`promote_wait`)·본문 예산(`reserve_body`)·본문 64 MiB. 본문은 기기가 이미 `for_gateway`/`rewrite_provider`를 거친 gateway 본문이라 그대로 키 gateway로 넘긴다. 응답은 `stream()`과 같은 함수(`block_rejected_api`: 키 거절 → `mark_auth_required`+짧은 차단, 잔액 소진 → 다음 달까지 차단 / `pass_api_stream`: `copy_metered`로 흘리며 `record_api_usage`)를 쓴다. 모델 ID는 본문의 `options.model.id`(없으면 `modelId`)에서 읽고, 못 읽으면 미확인 요청으로 센다. 로그는 기존 `format_usage_line`(`api-credit`)·`format_block_line`이고 session은 `-`다.
- **재시도 계약(유료 요청이 두 번 실행되지 않게).** 기기는 **요청 바이트를 보내기 전 실패**(허브 연결·TLS 실패, 요청 생성 실패)와, 허브가 표시 헤더(`x-ojak-hub`)와 `"error":{"submitted":false}`로 "공급자에 보내지 않았다"고 보장한 거절(목록 밖 ID·정책·상한·차단 409 `HUB_API_UNAVAILABLE`, 503 `HUB_BUSY`, 서비스에 쓰기 전 `HUB_SERVICE_UNAVAILABLE`)에서만 다음 후보로 넘어간다. 그 밖의 모든 이상(표시 없는 502/503/524 같은 Cloudflare 오류, 응답 머리 전 단절, 읽기 실패, `HUB_*` 오류 중 `submitted:false`가 없는 것)은 `mark_unhealthy` 뒤 `respond_execution_unknown`(502 `BRIDGE_EXECUTION_UNKNOWN`, `submitted:true`)으로 끝내고 다른 후보로 다시 보내지 않는다. 허브 서비스도 같다: gateway에 `forward`하기 전 실패만 `submitted:false`, 그 뒤 실패는 실행 여부 불명 502다.
- **기기 쪽.** `bridge_hub.rs::hub_accounts`가 `(구독 목록, API 목록)`을 돌려준다. `apiAccounts`가 없거나 형식이 틀리면 빈 목록이고 구독 목록 해석에는 영향이 없다. `sync_hub`는 받은 목록을 `State.hub_api`에 두고(허브에 못 닿으면 유지, 허브가 기기를 거절하거나 `hub-client.json`이 없어지면 비움), `candidates()`가 허브 API 계정마다 `Candidate { api_credit: true, key: "<공급자>|hub-api:<accountKey>", enabled: 기기 정책(paid.api / paid.openai_api) && !missing_subscription(anthropic), healthy: 마지막 조회 성공 && 최근 실패 없음 }`를 포트 0으로 더한다(gateway 프로세스는 띄우지 않는다). 이 기기 자신의 API 키가 후보에 있으면 `api_credit_pool`이 그것만 먼저 내고(`own`), 허브 키는 기기 키가 막히거나 이미 시도했을 때만 쓴다. `stream()`은 허브 키 후보면 `forward` 대신 `bridge_hub.rs::relay_api`로 `POST /hub/v1/api/<id>/<경로>`를 보낸다(헤더는 기기 키·서비스 토큰, 본문은 gateway 본문, 연결 10초·읽기 idle 300초, 전체 제한 없음). 응답은 loopback 소켓 한 쌍 어댑터(`pump` 스레드가 상태줄·`Content-Type`·`Retry-After`와 chunked로 다시 싼 본문을 쓴다)로 돌려 기존 `peek_response`·`copy_metered`가 그대로 쓴다. 금액 기록은 하지 않는다(`api_account_id`가 `None`이라 `record_api_usage`는 no-op). 키 거절·잔액 소진 판정은 기존 규칙을 그대로 쓰되 `mark_auth_required`는 건너뛰고, 허브 키의 차단은 둘 다 `QUOTA_BLOCK_MS`(30분)다(기기는 허브의 정책·잔액을 모르므로 허브가 다시 판정한다). `retain_quota_blocks`의 30분 재확인은 `gateway.hub.is_some()` 판정이라 허브 API 후보와 무관하다.
- 과금 전환 안전장치 `missing_claude_gateway`(켜진 Claude 프로필의 gateway가 빠졌으면 API로 넘어가지 않는다)는 허브 Claude gateway가 하나라도 떠 있으면 `auth_status != "authenticated"`인 프로필을 세지 않는다(0.37.1). 한 번도 로그인하지 않은 프로필이 남은 허브 기기에서 API 전환이 영영 막혔기 때문이다. 허브가 없거나, 로그인이 확인된 프로필의 gateway가 빠진 경우는 예전처럼 막는다.
- `hub.status`에 `apiAccounts`(숫자, 허브가 이 기기에 내주는 API 키 수)가 더해진다. `aam hub status`는 "허브 API 키: N개 (Anthropic a, OpenAI b)" 한 줄을 더한다(예전 허브면 줄이 없다).
- 알려진 한계: 허브 API 키의 요청별 사용 줄(`bridge.log`)은 기기에도 남는다(`api-credit`, 계정 칸은 `hub-api:<accountKey>`의 해시). 금액은 허브의 `api_credit_usage`에만 쌓인다. `/relay` 요청은 허브 로그에 기기 구분 없이 `session=-`로 남는다.

### 재시작·교대에도 남는 상태 (0.45.0)
- 대화별 계정 고정(`bridge_sessions` 표), 차단(metadata `bridgeBlocks`), 떠 있는 gateway(`bridgeGateways`: 포트·PID·시작 시각, 토큰 없음)를 저장한다(`save_runtime`, 바뀐 것만 2초마다). 새 작업자는 PID와 시작 시각이 맞는 gateway를 이어 쓴다(`GatewayProcess::Adopted`). 내부 listener 포트도 물려받으므로 gateway를 다시 띄우지 않는다. 창구(공식 CLI·API 키)를 연 계정 ID(`bridgeSources`)도 저장해 연결을 받기 전에 되살린다(`restore_sources`). 비워 두면 첫 동기화까지 gateway는 404를, 허브의 다른 기기는 빈 계정 목록을 받는다. 배포 전 시험은 `scripts/handoff-e2e.py`(서비스와 허브를 함께 교대).

### 허브 우선과 로컬 대체 (0.36.0, `bridge_failover.rs`)
- `Bridge::sync`는 허브를 먼저 묻는다(`sync_hub`가 허브 원천 목록을 돌려준다). 허브가 내주는 키와 같은 이 기기 로그인(broker 키·공식 CLI 프로필)은 **쉬게 둔다**: `desired`에 넣지 않고, 공식 CLI 계정은 `native::Source`도 만들지 않는다. 쉬는 로그인은 gateway 프로세스(실측 계정당 약 137MB)도, `source.ready()`의 공식 CLI 인증 조회도 만들지 않는다. 쉬는 수는 `State.shadowed`다.
- 쉬게 할 계정은 지금 받은 허브 목록과, 허브가 성공으로 답했을 때 저장해 둔 목록(서비스 metadata `hubCoveredAccounts`, 바뀔 때만 씀)의 합이다. 메모리의 `hub_known`은 서비스 재시작·허브 주소 변경으로 사라지므로, 그것만 보면 장애 중에 이 기기 로그인이 묻지 않고 넘어간다. 저장한 목록은 허브가 이 기기를 폐기했거나(`unauthorized`) `hub-client.json`이 없어지면 지운다. 이 기기에서 끈 허브 계정(`hubDisabledAccounts`)은 쉬게 하지 않는다.
- 허브에 닿지 못해도 받아 둔 목록(`hub_known`)으로 허브 gateway를 유지한다(이전과 같다). 실패가 이어진 시각은 `hub_probe.failing_since`다.
- `failover::Failover`가 `PROMPT_AFTER_MS`(2분) 넘게 닿지 않고 `shadowed > 0`이면 `hub.status.failover`를 `ask`로 알린다. 자동으로 넘어가지 않는다: 같은 구독을 두 곳에서 갱신하면 서로 로그인을 끊을 수 있어 사람이 정한다.
  - RPC `hub.failover {useLocal}`(`bridge::hub_failover_answer`): `true`면 `Mode::Local`이 되어 다음 sync부터 쉬던 로그인이 그 키를 차지한다(source를 만들어 인증을 확인하고, 쓸 수 있을 때만 gateway를 허브에서 바꾼다. 쓸 수 없으면 받아 둔 허브 gateway가 계속 맡는다). `false`면 이번 장애 동안 묻지 않는다(`declined`). 로컬 사용 중 `false`면 허브 우선으로 돌아간다. 물을 상태가 아니면 `HUB_FAILOVER_STALE`.
  - 허브가 다시 닿으면(`observe(true)`) 묻지 않고 허브 우선으로 돌아가며 거절 기록도 지운다. 다음 장애는 2분 뒤 다시 묻는다. 상태는 메모리에만 있어 서비스가 다시 시작하면 허브 우선이다.
  - 로그: `bridge.log`에 `<ms> hub-failover use-local|wait-for-hub|returned-to-hub` 한 줄.
- 앱: 트레이의 5초 조회(`TrayStatus::notify_hub_failover`)가 `hub-client.json`이 있을 때만 `hub.status`를 읽고, `ask`가 되면 장애마다 시스템 알림 한 번과 함께 대시보드를 띄운다. 질문은 대시보드의 `HubFailoverDialog`(창이 보일 때 10초마다 읽음)가 한다. 닫기(X·Esc)는 답이 아니라 이 장애 동안 숨김이다. 기기 허브 화면은 `local`·`declined` 상태와 전환 버튼을 보인다.

## 주의
- gateway는 상속된 `OMP_*`/`PI_*` 환경을 지우고 계정별 전용 `PI_CODING_AGENT_DIR=<AAM_HOME>/bridge/agent/<account_key(gateway key)>`로(0.30.0: 모델 캐시 `models.db`를 계정끼리 공유하면 낮은 플랜 목록이 다른 계정을 덮어 `Unknown model`이 났다) 띄운다. 안 그러면 사용자 설정이 요청을 다시 브릿지로 돌려 루프가 된다 (`bridge.rs:1943-1956`).
- `logs/bridge.log` 줄 형식은 데스크톱 사용량 화면이 그대로 파싱한다 (`apps/desktop/src-tauri/src/main.rs`의 `parse_usage_line`). 형식을 바꾸면 그 파서도 고친다. 줄 종류는 요청·차단·거절·포화이며, 사용량은 `->`가 있는 요청 줄만 센다.
  - 요청: `<ms> <provider>/<model> session=<끝8자> turn=<bool> tools=<n> -> <계정별칭12hex> [reserve-fallback] [api-credit]`. `api-credit`은 구독이 아니라 등록한 Console API 키(월 API 크레딧)로 보낸 요청이다(계정 별칭은 `apikey:<12hex>` identity의 sha256 앞 12 hex).
  - 차단(한도 응답을 받아 계정을 막을 때): `<ms> <provider>/<model> session=<끝8자> outcome=blocked account=<별칭> kind=<quota|rate> scope=<모델범위|-> until=<ms>:<provider|estimate>`
  - 거절(모든 후보가 못 받아 429/503으로 끝낼 때): `<ms> <provider>/<model> session=<끝8자> outcome=rejected reset=<ms>:<provider|estimate>|- causes=<별칭>:<코드>[:<until ms>],…`. 코드는 `quota`(관측 소진+공급자 리셋) / `cooldown`(리셋 모르고 Ojak이 건 30분 대기) / `rate`(속도 제한 차단) / `down`(gateway 중단) / `disabled` / `ready`. `reset=-`은 한도가 아닌 이유가 섞여 시각을 말할 수 없다는 뜻이다.
  - JSON 파싱 거절: `<ms> bridge/json session=- outcome=rejected category=<Eof|Syntax|Data|Io> line=<n> column=<n> declared=<n|-> received=<n>`. 본문·헤더 원문·파서 오류 원문은 기록하지 않는다. 기존 `outcome=` 제외 규칙으로 사용량 집계에서 빠진다.
  - 포화: `<ms> bridge/overload session=- outcome=overload scope=<public|native> class=<connection|model|poll> active=<n> limit=<n> suppressed=<n>`. 같은 종류는 5초에 한 줄만 기록하고 생략한 횟수를 다음 줄에 합친다. 기존 `outcome=` 제외 규칙으로 사용량·한도 차단 집계에 포함하지 않는다.
  - 이메일·조직·토큰·프롬프트는 어느 줄에도 넣지 않는다. 데스크톱 파서는 `outcome=` 칸이 있는 줄을 요청으로 세지 않는다.
- 사용 현황의 미경유 판정은 observer의 요청별 경로 근거를 사용한다. `bridge.status.sessions`는 계정 고정·프로젝트 표시용이고, 로그와 연결할 폴더가 없다는 이유로 미경유를 확정하지 않는다. 보조 세션 폴더용 `folders` 상태는 제거했다.
- `protocol/src/lib.rs:126`, `bridge.rs:153` 주석의 "models.yml `!cat`"은 옛 방식이다. 지금 확장은 `bridge.token` 파일을 직접 읽는다.

## Screen Flow / Lifecycle
<!-- screen-flows-v3: 2026-09-27, type=web-backend -->

| Stage | 상태 | 근거 |
|---|---|---|
| Create | ✅ | [bridge connection ✅] `aam omp-bridge connect` crates/launcher/src/main.rs:589 → omp_bridge.rs:381-441. Requires the broker (BROKER_REQUIRED at :384-386), write |
| Read | ✅ | [bridge connection ✅] GET /healthz without auth (bridge.rs:1197-1199). The RPC "bridge.status" (crates/service/src/lib.rs:512) returns Bridge::status (bridge.rs:1050) |
| Update | ⚡ | [bridge connection ✅] Re-running connect is idempotent and upgrades: if the installed extension is not current, it is uninstalled and reinstalled (omp_bridge.rs |
| Delete | ⚡ | [bridge connection ✅] `aam omp-bridge disconnect` (main.rs:590 → omp_bridge.rs:443-463) uninstalls the extension, runs scope_ojak_models(false) and detach_model_roles, and writes enabl |

### omp-bridge lifecycle matrix

| Entity | Create | Read | Update | Delete |
|---|---|---|---|---|
| bridge connection | ✅ | ✅ | ✅ | ✅ |
| ojak-* login | ✅ | ✅ | ⚡ | ❌ |
| sticky session | ✅ | ✅ | ✅ | ⚡ |
| gateway | ✅ | ✅ | ✅ | ✅ |

### Flow (graph)

```mermaid
graph TD
  UI["Desktop ConnectionsView: 연결"] -->|"aam omp-broker connect"| BRK["OMP auth broker :8765<br/>config.yml block + LaunchAgent"]
  UI -->|"aam omp-bridge connect"| CFG["bridge.json enabled=true"]
  CFG --> TICK["aam-service tick 2s<br/>ensure_token + bind :4020"]
  TICK -->|"sync ~60s: GET /v1/snapshot"| BRK
  TICK -->|"upload missing ojak-*"| BRK
  TICK -->|"spawn_gateway per identity"| GW["omp auth-gateway :4101-4199<br/>pool = 1 account"]
  TICK -->|"verified native profile"| NAT["Internal broker: OS-assigned loopback port<br/>Official CLI owns refresh"]
  CFG --> EXT["install aam-accounts.js<br/>enabledModels / modelRoles"]
  EXT --> MODEL["/model ojak-claude/*"]
  MODEL -->|"POST /v1/pi/stream"| BR["Bridge :4020"]
  BR --> CHOOSE{"choose: sticky 60m, reserve, hot, active, weekly"}
  CHOOSE -->|"forward"| GW
  GW -->|"broker-owned identity"| BRK
  GW -->|"native-owned identity"| NAT
  GW -->|"429 or quota"| BLOCK["block + retry next"]
  BLOCK --> CHOOSE
  CHOOSE -->|"none left"| Q429["429 Retry-After / 503"]
  UI -->|"aam omp-bridge disconnect"| OFF["uninstall ext + enabled=false<br/>gateways stopped, sessions cleared"]
```

### Sequence

```mermaid
sequenceDiagram
  actor U as User
  participant D as Ojak desktop
  participant L as aam CLI
  participant S as Bridge 127.0.0.1:4020
  participant B as Auth broker :8765
  participant G as auth-gateway 41xx
  participant O as omp + aam-accounts.js
  U->>D: 연결 버튼
  D->>L: omp-broker connect (if store not ready)
  L->>B: config.yml managed block + LaunchAgent kickstart
  D->>L: omp-bridge connect
  L->>S: bridge.json enabled=true
  S->>S: tick - ensure_token, bind 4020
  S->>B: GET /v1/snapshot
  S->>G: spawn_gateway (pool file, 1 identity)
  L->>S: poll healthz + bridge.status (no accounts: fail fast)
  L->>O: install extension, enabledModels, modelRoles
  S->>B: POST missing ojak-* credential (bridge.token)
  U->>O: /model ojak-claude/*
  U->>O: prompt on ojak-claude/model
  O->>S: POST /v1/pi/stream (sessionId, options.model)
  S->>S: request_target → choose (sticky 60m) → pin session
  S->>G: forward (Bearer auth-gateway.token)
  G->>B: use pinned identity credential
  alt first event is 429 or quota
    G-->>S: limit response
    S->>S: push Block, retry next candidate
  else ok
    G-->>S: SSE stream
    S-->>O: stream passthrough + bridge.log line
  end
```

### 이슈
- [medium] Delete: The ojak-* login cannot be deleted. omp_bridge::disconnect (omp_bridge.rs:443-463) removes the extension but leaves the ojak-* and legacy aam-* credentials in the broker. ConnectionsView (~:31) keeps counting them after 
- [medium] Update: The bridge token is generated once and reused by ensure_secret (bridge.rs:158), so it has no rotation path. The stored ojak-* credential expires 10 years out (aam-accounts.js:23,500, bridge.rs:63). If bridge.token is regenerated (file deleted or AAM_HOME changed), existing logins keep the old token.
- [low] Delete: Gateway stops through an explicit `stop()` call (bridge.rs:473) and has no Drop impl. If aam-service exits without a disable tick, `omp auth-gateway` children may be orphaned and keep holding 4101-4199.
- [low] Delete: Sticky sessions expire by age: memory keeps them 24h (bridge.rs:2064) while pins are effective for 60m (bridge.rs:93). There is no API or UI to release a pin, and the end of an omp session is not observed.
- [low] Delete: Broker disconnect exists in the CLI (main.rs:568) and Tauri (src-tauri main.rs:1095-1104), but the desktop screen calls broker status and connect, not disconnect (ConnectionsView.tsx:44,67), so it is ⚡ for UI users.
- [low] Read: A stale comment at bridge.rs:153 says omp reads the token via the models.yml `!cat` command. The extension actually reads bridge.token directly (aam-accounts.js:313-319).
- [low] Create: The provider ID table is duplicated in at least 5 places: bridge.rs:47-61, aam-accounts.js:15-21, omp_bridge.rs:78-86, aam-observer.js:24-25 BRIDGE_PROVIDERS/DIRECT_PROVIDERS, and state.ts providerAliases plus ConnectionsView bridgeProviderOrder. Changes are no

### 다음 할 일
- [ ] Delete (ojak-* login): in omp_bridge::disconnect, remove ojak-* credentials through a broker DELETE endpoint (if the broker offers one), or show a notice that /logout is needed. Decide explicitly how long legacy aam-* credentials are kept.
- [x] Delete (modelRoles): disconnect now reverts ojak-* role references to their upstream providers through `detach_model_roles` (`omp_bridge.rs:255`), keeping the originals in `omp-model-roles.json`.
- [ ] Update (token): after token regeneration, re-upload credentials for existing ojak-* logins from the service sync (it currently uploads only missing providers), or shorten `expires` so that refreshToken runs.
- [ ] Gateway: add Drop for Gateway or a shutdown hook that stops all gateways. At sync time, detect and reclaim orphan gateways by matching the pool-file path.
- [ ] Sticky: expose a release API or UI for a session. Consider shrinking the 24h in-memory retention to about STICKY_MS.
- [ ] UI: add a broker disconnect action to ConnectionsView, or document it as CLI-only.

- (0.30.0) sync는 broker snapshot에서 같은 `ojak-*` 공급자의 중복 로그인을 최신 id 하나만 남기고 `/v1/credential/<id>/disable`로 끈다(`duplicate_ojak_logins`). 원래 공급자·`aam-*` 로그인은 건드리지 않는다. 계정 해제의 `ompLogin: true`는 같은 이메일+조직의 원래 공급자 로그인을 끈다(`disable_omp_logins`).
- (0.30.2) 계정 선택(`candidates`)은 gateway별 모델 목록(`Gateway.models`, sync가 `/v1/models`로 채움)에 요청 모델이 없으면 그 구독 후보를 `enabled=false`로 뺀다. 목록을 모르면(`None`) 거르지 않는다. 같은 공급자라도 플랜마다 모델이 다르다(Codex free에는 gpt-6.2-astra 없음).
- (0.30.3) Codex `turn_rate_limit_exceeded`/`at capacity` 속도 제한은 `scope: "model:<id>"` 차단으로 그 모델만 막는다(`model_capacity_limit`, `scope_applies`). 다른 속도 제한은 계정 전체(`scope: None`) 그대로다.

## Linux (0.38.0)
- broker 감독은 macOS LaunchAgent(`ai.aam.omp-broker`) 대신 `systemd --user` 유닛 `aam-omp-broker.service`다(`~/.config/systemd/user/`, `omp auth-broker serve`, `Restart=always`). 소유 판정(`agent_disposition`)과 `omp-broker-agent.json` 소유 기록은 macOS와 같고, 앱이 만들지 않았거나 바뀐 유닛은 건드리지 않는다.
- Linux에서도 Ojak 호환 omp 포크를 쓴다. 릴리스 자산은 `omp-v2-linux-x64`·`omp-v2-linux-arm64`(확장자 없는 단일 실행 파일)이고 manifest `platforms`에 `linux-x64`·`linux-arm64` 항목이 있다. `aam omp-bridge update-omp`가 호스트(`linux`+`x86_64|aarch64`)에 맞는 자산을 받는다. Linux 항목이 없는 예전 릴리스는 Linux 호스트에서 유효하지 않은 후보로 건너뛰고, 다른 OS에서는 계속 쓴다.
- 포크 패치(`integrations/client-forks/oh-my-pi.patch`)의 `omp update`(포크 자신의 업데이터)는 아직 `darwin-arm64`·`win32-x64`만 안다. Linux는 `aam omp-bridge update-omp`를 쓴다. 포크 쪽은 다음 포크 갱신에서 맞춘다.
- 기본 omp 위치는 `~/.local/bin/omp`다(`OMP_NATIVE_BIN`으로 바꿀 수 있다). 이 기기에 이미 있는 업스트림 omp는 건드리지 않고, 교체는 사용자가 `update-omp`를 실행할 때만 한다.
