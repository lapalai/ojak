# hub

## 개요
`aam-hub`(`crates/hub`)는 구독 로그인을 가진 기기(허브, 지금은 110 서버)의 `aam-service` 앞에서 다른 기기(devices)를 인증하는 작은 HTTP 프로그램이다. 기기는 초대 문자열 또는 승인 코드로 한 번 등록하고, 이후 기기의 omp `auth-gateway`가 허브에서 **access token만** 받는다. 설계: `docs/specs/2026-11-30-linux-and-device-hub.md`(2·3단계), 승인 코드로 새 기기 붙이기는 `docs/specs/2026-12-01-hub-device-approval.md`. API 키 중계(0.37.0)는 이 문서의 `api/` 경로와 [omp-bridge](omp-bridge.md)에 있다. 원격 배정·`claude` CLI 경로·Linux는 이 문서의 범위 밖이다.

허브는 이 기기 안 주소(`127.0.0.1`)에만 열린다. 다른 기기는 **Cloudflare Tunnel + Cloudflare Access(서비스 토큰)** 를 거쳐 `https://<허브 호스트>`로 들어온다. 기기에는 Ojak 말고 따로 깔 것이 없다(나가는 HTTPS만 쓴다).

```mermaid
flowchart LR
  subgraph DEV["기기"]
    G["omp auth-gateway"] -->|"내부 토큰"| S2["aam-service 내부 listener<br/>/hub/&lt;계정&gt;"]
  end
  S2 -->|"HTTPS + 서비스 토큰 + 기기 키"| CF["Cloudflare<br/>Access: Service Auth"]
  subgraph HUB["허브: 110 서버"]
    C["cloudflared<br/>access.required"] -->|"127.0.0.1:4030"| H["aam-hub"]
    H -->|"127.0.0.1 내부 listener<br/>/native/&lt;계정&gt;"| S["aam-service"]
  end
  CF --> C
```

## 보안 불변식
- **listen 주소**: `serve`는 `127.0.0.1`에만 연다. 포트는 둘이다: 기기용 4030(`--port`)과 승인 요청 전용 4031(`--claim-port`). 다른 주소를 고르는 옵션은 없다. 밖에서 들어오는 길은 같은 기기의 cloudflared뿐이다.
- **인증은 세 겹이다.**
  1. Cloudflare Access 서비스 토큰(`CF-Access-Client-Id`·`CF-Access-Client-Secret`). 맞지 않으면 요청이 허브 기기에 오지 않는다. 모든 기기가 같은 토큰을 쓴다(기기 구분용이 아니라 인터넷에서 허브를 가리는 용도).
  2. cloudflared의 `access.required`가 Access JWT의 서명과 AUD를 확인한다(운영자가 ingress에 설정).
  3. Ojak 기기 키. 기기마다 다르고 기기 단위로 폐기한다.
- 허브는 `Cf-Access-Jwt-Assertion` 헤더가 **있는지만** 본다(`healthz` 제외). 없으면 403 `HUB_ACCESS_REQUIRED`. Access 애플리케이션이 지워졌거나 Bypass 정책으로 바뀐 것을 알아채기 위한 것이고, 서명 검증은 2번이 한다. 숨은 `--no-access-check`는 시험과 이 기기 안 확인 전용이다.
- **4031은 인터넷에서 토큰 없이 닿는 유일한 길이다.** 공개 경로 셋(`POST /hub/v1/claims`, `GET`·`DELETE /hub/v1/claims/<32 hex>`)만 받고 나머지는 404다(`accounts`·`native`·`pair`·`approvals`·`healthz` 포함). Access 헤더를 보지 않는다(Bypass 앱은 JWT를 주지 않는다). 본문 4 KiB, 응답에는 같은 `x-ojak-hub`. 서비스 토큰과 기기 키는 **승인된 요청을 만든 PC**(요청 비밀을 가진 쪽)에게 한 번만 가고, 두 번째 조회는 404다. 모르는 ID·틀린 비밀·만료·거절·이미 받아 감은 모두 404 `HUB_CLAIM_NOT_FOUND`로 구분하지 않는다. 승인 목록에는 코드를 내지 않는다(승인하는 사람이 새 PC 화면의 6자리를 직접 넣는다).
- 허브 밖으로 나가는 것은 access token뿐이다. refresh token과 API 키는 나가지 않는다. 허브는 토큰을 직접 읽지 않고 `aam-service` 내부 listener(`/native/<id>/...`)로 요청을 전달만 한다. API 키 계정(`tool=="api"`)은 `hub.accounts`의 `accounts`(구독)에 없고 `apiAccounts`에만 식별 정보로 보이며, 키 값은 `api/` 경로로도 나가지 않는다(요청만 대신 보낸다).
- 내부 listener로 넘기는 요청 헤더는 `Accept`·`Content-Type`·`If-None-Match`·`OMP-Auth-Broker-Capabilities`뿐이다. Cloudflare가 붙인 헤더(접속 주소, Access JWT, 서비스 토큰)는 넘기지 않는다. 기기의 `Authorization`은 내부 listener 토큰(`AAM_HOME/bridge-native.token`, 프록시할 때마다 읽고 들고 있지 않는다)으로 바뀐다.
- 허브가 만든 모든 응답에는 `x-ojak-hub: 1`과 `Cache-Control: no-store`가 붙는다. 기기는 이 표시가 없는 401·403(Cloudflare가 만든 것)을 "기기 폐기"로 읽지 않는다.
- 기기 키(32바이트 hex), 페어링 코드, 승인 요청의 비밀·코드·요청 주소는 sha256만 저장한다(승인 코드 해시는 요청 ID를 섞는다). 승인으로 만든 기기 키는 받아 갈 때 처음 만들어 평문이 디스크에 남지 않는다. 키 해시는 `devices` 출력에도 내지 않는다. 비교는 상수 시간이다.
- 서비스 토큰의 Client Secret은 argv로 받지 않는다(`setup`이 표준 입력으로 읽는다). `hub.json`(0600)에 저장하고 `pair`가 초대 문자열에 넣을 때만 읽는다. 로그·오류에는 넣지 않는다.
- 로그는 stderr에 사건당 한 줄(`hub pair device=<id>`, `hub revoke device=<id>`, `hub auth-failure reason=...`, `hub pair-rejected`, `hub access-missing`, `hub claim-created`, `hub claim-joined device=<id>`, `hub claim-approved by=<기기 id|host>`)만 남기고 IP·키·코드·서비스 토큰·이메일은 넣지 않는다. 거절 로그는 통틀어 5초에 한 줄이다. IP는 잠금 계산을 위해 메모리에만 둔다.
- 이미 출력이 시작됐을 수 있는 요청을 다른 계정으로 다시 보내지 않는다. 프록시는 요청 한 번을 한 계정에만 전달하고 재시도하지 않는다.

## 명령
| 명령 | 동작 |
|---|---|
| `aam-hub setup --url <https://호스트> --access-client-id <ID>` | Client Secret을 표준 입력으로 읽어(터미널이면 화면에 보이지 않게) 공개 주소와 서비스 토큰을 `hub.json`에 저장 |
| `aam-hub serve [--port <포트>] [--claim-port <포트>]` | `127.0.0.1`의 기기용 포트(기본 4030)와 승인 요청 전용 포트(기본 4031)에 HTTP API를 연다. 둘 중 하나라도 못 열면 `HUB_BIND_FAILED` |
| `aam-hub approvals [--json]` | 승인을 기다리는 요청(이름·요청 시각·남은 시간, **코드 없음**). `--json`은 `{"claims":[{name,createdAt,expiresAt}]}` 한 줄 |
| `aam-hub approve <6자리 코드> [--json]` | 새 PC 화면의 코드로 요청을 승인(허브 기기 자신이 승인할 때). `--json`은 `{"name":"…"}` 한 줄. 틀린 코드 5번이면 10분 잠금(`HUB_CLAIM_LOCKED`). 승인자는 `host` 하나로 센다 |
| `aam-hub pair [--name-hint <메모>] [--json]` | 10분짜리 1회용 코드를 만들고 초대 문자열 한 줄을 출력. `setup` 전이면 `HUB_NOT_SET_UP`. `--json`은 stdout에 `{"invite":"…","expiresAt":<ms>}` 한 줄만(앱용) |
| `aam-hub info [--json]` | 허브 주소와 기기 목록. `--json`은 `{"url":"…","devices":[{id,name,createdAt,lastSeenAt,revoked}]}` 한 줄. 서비스 토큰·키 해시는 내지 않는다. 설정이 없으면 `HUB_NOT_SET_UP` |
| `aam-hub devices [--json]` | 번호·이름·등록·마지막 사용·폐기 여부 |
| `aam-hub usage --json [--since <ms>] --until <ms>` | 허브 자기 색인(`local-usage.sqlite3`, 읽기 전용 ATTACH)과 기기가 올린 `hub-usage.sqlite3`를 합친 토큰 합계 한 줄 JSON(`totals`·`devices[]`·`tools`·`models`·`overlapRecords`·`warnings`). 같은 응답 키(rk)는 출력 토큰이 큰 행 하나만 센다(동률은 허브 먼저). 기기별 숫자는 중복 제거 전 |
| `aam-hub revoke <기기 번호> [--json]` | 폐기. 실행 중인 `serve`는 요청마다 파일을 다시 읽어 재시작 없이 적용. `--json`은 `{"revoked":true\|false}`(이미 폐기돼 있으면 false) |

`--json`을 준 `pair`·`info`·`revoke`·`approvals`·`approve`는 실패를 stderr에 `<메시지> (<CODE>)`로 낸다(`aam`과 같은 꼬리 형식, 앱이 코드를 되살린다). 그 밖의 호출은 메시지만 낸다. 앱은 sidecar `aam-hub`(번들에 포함, `scripts/build.mjs`·`tauri.conf.json`의 `externalBin`)를 먼저, 없으면 `~/.local/bin/aam-hub`을 부른다([desktop](desktop.md)).

초대 문자열(`aam_protocol::hub::Invite`): `ojak-hub-1,<주소>,<코드>,<Client ID>,<Client Secret>`. 서비스 토큰이 들어 있으므로 기기에서는 `aam hub join` 실행 뒤 표준 입력으로 붙여 넣는다(명령 인자로 받지 않는다). 코드는 한 번만 쓸 수 있지만 **서비스 토큰은 계속 유효하다.** 초대 문자열을 채팅·메모에 남기지 않는다.

## 파일(`AAM_HOME`)
- `hub.json`(0600): `{"version":1,"url","accessClientId","accessClientSecret"}`. `setup`이 쓴다. 형식이 다르면(예전 `bind` 형식 포함) `HUB_NOT_SET_UP`으로 다시 `setup`하게 한다.
- `hub-devices.json`(0600): `{"version":1,"pending":[{"codeSha256","expiresAt"}],"devices":[{"id","name","keySha256","createdAt","lastSeenAt","revoked"}]}`. `hub-devices.lock`(flock)과 프로세스 mutex로 막고, 읽고 고쳐서 임시 파일에 쓴 뒤 rename한다. 형식이 깨졌으면 덮어쓰지 않고 `HUB_STATE_UNREADABLE`로 멈춘다. `lastSeenAt`은 기기당 1분에 한 번만 갱신한다.
- `hub-claims.json`(0600): `{"version":1,"claims":[{"id","secretSha256","codeSha256","name","createdAt","expiresAt","approved","addressSha256"}]}`. `hub-claims.lock`(flock)과 프로세스 mutex, 같은 원자 쓰기. `serve`와 `aam-hub approve`가 같은 파일을 쓴다. 만료된 요청은 읽고 쓸 때마다 지운다. 받아 갈 때는 요청 잠금을 먼저 잡고 안에서 `hub-devices.json`에 기기를 등록한 뒤 요청을 지운다(기기 파일을 못 쓰면 요청은 남아 다시 조회할 수 있다).
- 기기 쪽 `hub-client.json`은 launcher(`aam hub join`)와 `aam-service`가 다룬다([launcher](launcher.md), [omp-bridge](omp-bridge.md)).
- `hub.accounts` RPC(`aam-service`)가 허브에 계정 목록과 내부 포트를 준다. 허브는 2초만 캐시한다. 옛 서비스(`METHOD_NOT_FOUND`)나 연결 실패는 503 `HUB_SERVICE_UNAVAILABLE`이고, 옛 서비스일 때는 Ojak 업데이트를 안내한다. 계정마다 `auth`(`ok`·`unknown`·`failing`, 서비스가 안 주면 `unknown`)가 있고 `GET /hub/v1/accounts`에 그대로 실린다. 서비스는 표시용 `email`도 주지만 허브는 읽지 않는다. 기기 쪽(`bridge_hub.rs`)은 `auth`가 없거나 모르는 값이면 `unknown`으로 읽고 목록 전체를 실패로 보지 않는다.

- `POST /hub/v1/load`(기기 키): 본문 `{"active":{"<계정 별칭 12 hex>":대화 수}}`. 허브는 기기별 마지막 값을 메모리에만 75초 두고, 전체 합을 `hub.load` RPC로 이 기기 서비스에 넘겨 허브 기기의 대화 수를 받은 뒤, 요청한 기기를 뺀 합계를 같은 모양으로 돌려준다. 허브가 내주는 구독 계정(`hub.accounts`)만 세어 합집합이 상한(256)을 넘지 않는다. 계정 목록을 모르면 503이고, `hub.load`만 실패하면 나머지 기기 합계만 준다.

## HTTP (`/hub/v1`)
허브 프로세스는 평문 HTTP다. 전송 암호화는 기기↔Cloudflare(TLS)와 Cloudflare↔cloudflared(터널)가 맡는다. 오류는 `{"error":{"code","message"}}`(한국어).

| 경로 | 인증 | 동작 |
|---|---|---|
| `GET /healthz` | 없음(Access 헤더도 보지 않음) | `{"ok":true,"version"}` |
| `POST /pair` | 코드 | `{"code","name"}` → `{"deviceId","token"}`. 코드는 1회용·10분. 틀림/만료/사용됨 403 `HUB_PAIR_REJECTED`, 같은 주소 10분 안 5회 실패 뒤 429 `HUB_PAIR_LOCKED` |
| `GET /accounts` | 기기 키 | `{"accounts":[{id,provider,identityKey,accountKey,auth,credits?}],"apiAccounts":[{id,provider,accountKey}]}`. `accounts`는 구독 계정뿐이라 예전 기기(0.36.x)는 API 계정을 구독 계정으로 읽지 않는다. `apiAccounts`는 허브 정책이 그 공급자의 API 사용을 허용하고 월 상한 아래인 키만이고 키·지문·이메일은 없다. `credits`(0.39.1)는 허브가 조회한 Codex 크레딧 관측(`CreditsState`)이며 기기는 자기 `useCreditsAfterLimit`이 켜졌고 관측이 신선할 때만 크레딧 전환 근거로 쓴다(`bridge.rs::hub_credit_fallback`) |
| `ANY /native/<accountId>/<rest>` | 기기 키 | `127.0.0.1:<nativePort>/native/<accountId>/<rest>?<쿼리>`로 전달. **구독 계정만 받는다.** 목록에 없는(API 키 계정 포함) 계정은 404 `HUB_ACCOUNT_UNAVAILABLE`, 서비스·listener 불가는 503 |
| `POST /api/<API 키 계정 ID>/<gateway 경로>` | 기기 키 | 모델 요청 중계(0.37.0). `apiAccounts`에 있는 ID만 받는다(구독 ID·모르는 ID는 404). 본문 64 MiB(수신 마감 120초), 쿼리는 400. 서비스 `/relay/<id>/<경로>`로 `Authorization: Bearer <내부 토큰>`을 붙여 넘기고 요청 헤더는 `content-type`·`accept`·`user-agent`·`x-omp-*`만 넘긴다. 응답은 `native/`처럼 머리를 걸러 흘리되 서비스 읽기 대기는 300초(토큰 사이 간격), 기기 쪽 쓰기 대기도 300초. 동시 연결은 따로 32개(넘으면 503 `HUB_BUSY`) |
| `POST /usage` | 기기 키 | 토큰 사용 기록 업로드(0.43.0). `{"v":1,"reset":bool,"rows":[[rk,ts,tool,model,inp,outp,cr,cw,cost\|null,flags],…]}`, 최대 4000행·본문 4 MiB. 하나라도 형식이 틀리면 400 `HUB_BAD_REQUEST`로 전부 거절. (기기, rk) 기준 덮어쓰기라 재전송해도 늘지 않고, `reset`이면 그 기기 행을 먼저 지운다. 저장 실패 503 `HUB_USAGE_STORE_FAILED` |
| `GET /approvals` | 기기 키 | `{"claims":[{name,createdAt,expiresAt}]}`. 승인되지 않은 대기 요청만, 코드 없음 |
| `POST /approvals` | 기기 키 | `{"code":"123456"}` → `{"name"}`. 코드가 맞는 대기 요청을 승인으로 표시. 없음·만료·형식 오류는 404 `HUB_CLAIM_NOT_FOUND`, 이 기기(기기 ID별)가 10분에 5번 틀리면 429 `HUB_CLAIM_LOCKED`(잠긴 동안은 맞는 코드도 받지 않음) |

기기 키가 없거나 모르거나 폐기됐으면 401 `HUB_DEVICE_UNAUTHORIZED`.

`api/` 경로의 오류 본문은 `{"error":{code,message,"submitted":false|true}}`다. 허브가 요청을 서비스에 **쓰기 전에** 낸 거절(404·400·405·503 `HUB_BUSY`·`HUB_SERVICE_UNAVAILABLE`)은 `submitted:false`로, 기기가 다른 키로 안전하게 넘어가도 된다는 보장이다. 서비스에 쓴 뒤 머리 전에 끊기면 502 `HUB_UPSTREAM_UNKNOWN`(`submitted:true`)이고 기기는 다시 보내지 않는다. 서비스가 낸 409 `HUB_API_UNAVAILABLE`(정책 꺼짐·상한 초과·차단·키 gateway 없음)도 `submitted:false`다.

### 승인 요청(4031, 공개)
| 경로 | 인증 | 동작 |
|---|---|---|
| `POST /hub/v1/claims` | 없음 | `{"name":"<1~60자>"}` → 201 `{"claimId":"<32 hex>","secret":"<43자 base64url>","code":"<6자리 숫자>","expiresAt":<ms>}`. 10분 유효. 대기 요청은 전체 20개, 같은 주소(`CF-Connecting-IP` 우선, 없으면 소켓 주소)에서 10분에 3개까지(넘으면 429 `HUB_CLAIM_LIMITED`). 코드는 대기 요청끼리 겹치지 않는다 |
| `GET /hub/v1/claims/<claimId>` | `Authorization: Bearer <secret>` | 대기 중 200 `{"state":"pending","expiresAt"}`. 승인됨 200 `{"state":"approved","deviceId","token","url","accessClientId","accessClientSecret"}` — **이 응답을 만들 때 기기를 등록**한다(`url`·서비스 토큰은 `hub.json`에서, `setup` 전이면 503 `HUB_NOT_SET_UP`). 응답이 도중에 끊길 수 있으므로 요청은 남기고(만료를 최소 2분 뒤로 늘림), 다시 받으면 **쓰인 적 없는** 이전 기기를 지우고 새 키를 준다. 그 밖에는 모두 404 `HUB_CLAIM_NOT_FOUND`. 비밀 비교는 상수 시간 |
| `DELETE /hub/v1/claims/<claimId>` | Bearer secret | 204. 받아 가기 전이면 취소, 받아 간 뒤면 "받았다"는 알림이라 요청만 지우고 기기는 남긴다. 모르면 404 |

- 이 listener는 위 세 경로만 받는다. 그 밖의 경로는 404, 허용되지 않은 메서드는 405, 본문 4 KiB 초과는 413. 연결은 별도 한도(64)를 센다.
- 주소별 한도는 **대기 중인 요청**을 센다(받아 가거나 취소하면 줄어든다). 틀린 승인 코드 잠금은 프로세스 메모리에만 있어 `serve`를 다시 시작하면 초기화되고, 허브 CLI(`aam-hub approve`)의 시도는 그 프로세스 안에서 `host`로 센다.
- 받아 갔지만 알림이 없던 요청이 만료되면, 그 기기가 한 번도 쓰이지 않았을 때만(`lastSeenAt` 없음) 함께 지운다. 응답이 끊겨 주인 없는 기기가 남지 않게 하고, 알림만 놓친 채 쓰이고 있는 기기는 지우지 않는다.

- 틀린 코드 잠금은 `CF-Connecting-IP`(Cloudflare가 적는 실제 접속 주소)별로 건다. 연결은 모두 같은 기기의 cloudflared에서 오므로 소켓 주소로는 나눌 수 없다. 이 헤더가 없으면 소켓 주소를 쓴다.
- 서버 한도: 동시 연결 64(넘으면 503 `HUB_BUSY`)이고 `api/` 경로는 그중 32개만 따로 센다(기존 경로가 굶지 않게), 요청 머리 16 KiB, 본문 1 MiB(`api/`만 64 MiB), 요청 수신 30초, 내부 listener 응답 대기 45초(`api/`는 300초). 프록시는 `Connection: close`로 내부에 요청하고 응답 머리의 hop-by-hop 헤더만 빼고 본문을 EOF까지 버퍼 없이 흘린다. 요청 본문은 Content-Length만 받는다(chunked는 411). 경로 조각의 `.`·`..`·빈 조각은 400이다.
- 기기는 snapshot long-poll을 허브까지 걸지 않는다(기기의 `aam-service`가 재운 뒤 짧은 요청 한 번으로 바꾼다, [omp-bridge](omp-bridge.md)). 허브가 받는 요청은 모두 짧다.

실측(2026-12-01, cloudflared 2026.3.0 quick tunnel + echo 서버): 터널은 origin에 HTTP/1.1로 넘기고 본문 있는 POST·DELETE와 빈 POST를 모두 `Content-Length`로 준다(chunked 아님). `Authorization`·`If-None-Match`·`CF-Access-*` 요청 헤더와 `ETag`·`x-ojak-hub`·`Cache-Control` 응답 헤더가 그대로 지나간다.

## 운영 설정(110 서버)
한 번만 한다. Cloudflare 대시보드 작업(1~3)은 계정 주인이 직접 한다.

1. **서비스 토큰**: Zero Trust → Access controls → Service credentials → Service Tokens → Create. Client ID와 Client Secret을 복사한다(Secret은 이때만 보인다). 만료 기간을 정하고, 만료 1주 전 알림을 켜 둔다.
2. **Access 애플리케이션**: Self-hosted, 도메인 `<허브 호스트>`(예: `ojak-hub.lapal.ai`). 정책은 **Action = Service Auth**, Include = 위 서비스 토큰 하나만. Allow·Bypass 정책을 함께 두지 않는다. 애플리케이션의 **AUD 태그**를 복사한다.
3. (선택) Zero Trust 설정의 **Strict service token authentication**. 계정 전체 설정이라 서비스 토큰을 쓰는 다른 애플리케이션의 거절 응답도 바뀐다. 켜지 않아도 된다: Service Auth 정책만 있는 애플리케이션은 지금도 403으로 거절하고, 기기는 302도 Access 거절로 읽는다.
4. **cloudflared ingress**(`~/.cloudflared/config.yml`): `*.lapal.ai` 와일드카드보다 **앞에** 넣는다. 적용 순서는 delivery 리포 `deploy/README.md`의 무중단 절차(replica 등록 → config 교체 → kickstart → 확인 → replica 제거)를 따른다.
   ```yaml
   - hostname: ojak-hub.lapal.ai
     service: http://127.0.0.1:4030
     originRequest:
       access:
         required: true
         teamName: <Zero Trust 팀 이름>
         audTag:
           - <2에서 복사한 AUD 태그>
   ```
   DNS는 `cloudflared tunnel route dns <터널> ojak-hub.lapal.ai`(또는 대시보드의 CNAME). `*.lapal.ai` 와일드카드가 이미 같은 터널을 가리키면 생략해도 된다.
   **승인 요청 경로(4031, 선택)** — 새 PC를 승인 코드로 붙이려면 Access Bypass 앱과 ingress 규칙을 더한다.
   - Cloudflare Access: 같은 호스트의 경로 `ojak-hub.lapal.ai/hub/v1/claims`에 **Bypass(Everyone)** 정책을 가진 애플리케이션을 하나 더한다. Access는 가장 구체적인 경로의 앱을 적용하므로 `/hub/v1/claims`만 덮고 나머지는 위 Service Auth 앱이 그대로다([Application paths](https://developers.cloudflare.com/cloudflare-one/access-controls/policies/app-paths)). 하위 경로 `/hub/v1/claims/*`도 포함한다.
   - cloudflared ingress: 위 `ojak-hub.lapal.ai` 규칙보다 **앞에** 둔다. `access.required`를 넣지 않는다(Bypass는 JWT를 주지 않는다).
     ```yaml
     - hostname: ojak-hub.lapal.ai
       path: ^/hub/v1/claims(/[0-9a-f]{32})?$
       service: http://127.0.0.1:4031
     ```
   - 확인: 서비스 토큰 없이 `curl -i -X POST https://ojak-hub.lapal.ai/hub/v1/claims -d '{"name":"확인"}'`이 201이고(`x-ojak-hub: 1`), `curl -i https://ojak-hub.lapal.ai/hub/v1/accounts`는 여전히 **403**이어야 한다. 확인으로 만든 요청은 10분 뒤 사라지거나 `DELETE`로 지운다.
5. `aam-hub setup --url https://ojak-hub.lapal.ai --access-client-id <ID>` 실행 뒤 Secret을 붙여 넣는다.
6. `aam-hub serve`를 상주시킨다. 110에서는 `~/Library/LaunchAgents/ai.aam.hub.plist`(`RunAtLoad`·`KeepAlive`, 로그 `AAM_HOME/logs/hub.{stdout,stderr}.log`)를 손으로 만들어 `launchctl bootstrap gui/<uid>`로 올렸다. `aam`의 설치·제거가 관리하지 않는 파일이다.
7. 기기마다: (a) 새 기기에서 `aam hub request --url <허브 주소>`로 6자리 코드를 띄우고, 붙은 기기(또는 허브에서 `aam-hub approve <코드>`)에서 승인하거나, (b) 허브에서 `aam-hub pair` → 기기에서 `aam hub join` 실행 뒤 초대 문자열 붙여 넣기.

확인: 서비스 토큰 없이 `curl -i https://ojak-hub.lapal.ai/hub/v1/healthz`가 **403**(Cloudflare가 막음)이어야 한다. 200이면 Access 정책이 걸리지 않은 것이다.

현재 상태(2026-12-01, Cloudflare 계정 `lapal.ai.ko@gmail.com`, 팀 `sparkling-river-902c`):
- 서비스 토큰 `ojak-hub devices`(만료 2027-12-01). 110의 `hub.json`에 들어 있다. 개발 Mac의 `~/.config/ojak-hub/access-service-token.json`(0600)에도 사본이 있다(지워도 된다. 다시 필요하면 Rotate).
- Access 애플리케이션 `Ojak Hub`: `ojak-hub.lapal.ai`, 정책 `Ojak Hub devices (service token)`(Service Auth, 위 토큰만). AUD `7af15843777a3fed619ff85c6a2cf95356947f21f3eec9aed650f9ec56200433`.
- Strict service token authentication은 켜지 않았다(같은 계정의 `lio SSH`·`R2D2` 애플리케이션이 서비스 토큰을 쓴다).
- DNS는 `*.lapal.ai` 와일드카드가 110 터널(`lapal-mbp-server`)을 가리켜 따로 만들지 않았다.
- 110: `~/Applications/Ojak.app` 0.34.0(`ai.aam.service`), `~/.local/bin/aam-hub` 0.34.0(`ai.aam.hub`, 127.0.0.1:4030 + 승인 요청 127.0.0.1:4031). cloudflared ingress에 `ojak-hub.lapal.ai`(Access 검증 포함)와 그 앞의 승인 경로 규칙(`path: ^/hub/v1/claims(/[0-9a-f]{32})?$` → 4031)이 있다. 이전 설정은 `~/.cloudflared/config.before-ojak-hub-20261201.yml`·`config.before-ojak-hub-claims-20261202.yml`에 있다. 110에는 omp가 없어 브릿지 공개 포트(4020)와 gateway는 뜨지 않는다(허브 전용).
- Access 애플리케이션 `Ojak Hub claims`: `ojak-hub.lapal.ai/hub/v1/claims`, 정책 `Ojak Hub claims (public)`(Bypass, Everyone), 2026-12-02.
- `aam-hub` 실행 파일을 같은 자리에 덮어쓰면(`cp`) macOS가 이전 서명 캐시로 실행을 막는다(`OS_REASON_CODESIGNING`, LaunchAgent가 `spawn scheduled`에 머묾). 교체는 새 파일에 복사한 뒤 `mv`로 바꾼다.
- 밖에서 확인(개발 Mac → Cloudflare → 110): 토큰 없음 → 403(Cloudflare), 토큰 있음 `healthz` → 200, 기기 키 없음 → 401 `HUB_DEVICE_UNAUTHORIZED`, 초대 문자열 등록 → 계정 목록(Codex 1개) → `native/<계정>/v1/snapshot` 200(access token 있음, `refresh`는 자리표시 `__remote__`) → `revoke` 뒤 401.
- **110의 Claude 계정은 허브 목록에 없다(`auth-required`).** 2026-12-02 확인: `claude auth status`는 로그인돼 있지만 로그인 키체인이 잠겨 있어 SSH·GUI 세션 모두 `security find-generic-password -w`가 거절된다(종료 코드 36). `~/.claude/.credentials.json`은 오래전 만료된 예전 로그인이며, 잠긴 키체인 대신 이 파일로 넘어가지 않게 일부러 막았다(`access_claude.rs`). 110 화면에서 로그인 키체인을 풀어야 한다(로그인 비밀번호 필요).
- 밖에서 확인(2026-12-02, 개발 Mac → Cloudflare → 110): 토큰 없이 `healthz`·`accounts`·`approvals`·`claimsx`·`claims/../accounts` → 403, `POST /hub/v1/claims` → 201(`x-ojak-hub: 1`). 별도 데이터 폴더의 `aam hub request --url ojak-hub.lapal.ai` → 코드 → 이 Mac 서비스의 `hub.approvals`에 대기 표시 → 틀린 코드 거절 → `hub.approve` → 새 기기 등록·허브 계정 1개 수신 → 시험 기기 `revoke`.
- 남은 것: 실제 omp가 허브 계정으로 모델을 호출하는 확인(이 Mac은 같은 Codex 계정이 로컬에 있어 허브 것을 쓰지 않는다), 다른 실제 PC 등록, Windows.

서비스 토큰을 바꿀 때(만료·유출): Cloudflare에서 Rotate → 허브에서 `setup` 다시 → 기기마다 `aam hub leave` 뒤 새 초대 문자열로 `join`. 기기는 Access 거절을 폐기로 읽지 않으므로 그 사이 받아 둔 계정 연결은 유지하지만 새 access token은 받지 못한다.

### 2026-12-10: 허브를 Mac mini로 옮김

위 110 항목은 그날까지의 기록이다. 지금 허브는 사무실 Mac mini(`liomac@192.168.0.136`, 이 Mac의 SSH 별칭 `macmini`, 사무실 LAN에서만 접속)에서 돈다.

- 주소(`ojak-hub.lapal.ai`), Access 애플리케이션 둘, 서비스 토큰은 그대로다. `hub.json`과 `hub-devices.json`을 110에서 그대로 복사해 이미 붙은 기기는 다시 등록하지 않았다.
- Mac mini: `~/Applications/Ojak.app` 0.36.0(2026-12-11, `ai.aam.service`). 허브는 `~/Library/LaunchAgents/ai.aam.hub.plist`가 앱 번들 안의 `aam-hub serve --port 4030`을 띄운다(4031 포함). 앱을 교체하면 `aam-hub reload`(0.45.0부터 무중단, 그 전 버전에서 올릴 때만 `launchctl bootout`→`bootstrap`). 구독 로그인(Claude 5·Codex 1)은 `liomac`에 있고 omp 연결도 켜져 있다. macOS 계정 `lio`·`antonio`는 각자 `~/Applications/Ojak.app`을 두고 이 허브에 기기로 붙어 있다(포트 묶음이 계정마다 다르다).
- 터널 `ojak-hub-macmini`(`5bf3006f-311a-46ce-9ade-eaea29357799`): `~/.cloudflared/config.yml`에 위 ingress 두 규칙이 있고, `~/Library/LaunchAgents/com.cloudflare.cloudflared.ojak-hub.plist`(로그 `~/Library/Logs/cloudflared-ojak-hub.log`)가 띄운다. DNS `ojak-hub.lapal.ai`는 이 터널의 CNAME이다(와일드카드보다 우선). 터널은 110의 `cert.pem`으로 만들었다(터널 관리 명령은 110에서 한다). 110에 있던 자격 파일 사본은 2026-12-11에 지워, 자격 파일은 Mac mini에만 있다. 2026-12-11부터 이 터널은 허브 전용이 아니다: 인프라 세션이 Orca용 `macmini.lapal.ai → 127.0.0.1:6768` 규칙을 허브 두 규칙 뒤에 더했다(백업 `config.yml.bak-20261211-before-orca`). 이 파일을 바꿀 때는 허브 두 규칙의 순서(claims 먼저, 그다음 Access 붙은 본체)와 `access.required`를 지킨다.
- LaunchAgent라 **Mac mini에 `liomac`이 화면 로그인돼 있어야** 허브와 터널이 뜬다. FileVault가 켜져 있어 자동 로그인은 쓸 수 없고, 암호화를 유지하기로 했다(2026-12-10 소유자 결정). 재부팅 뒤에는 화면이나 Jump Desktop으로 한 번 로그인해야 허브가 다시 뜬다.
- 110: `ai.aam.hub`를 내리고 plist를 `ai.aam.hub.plist.moved-to-macmini-20261210`로 바꿨다. cloudflared 설정에서 허브 규칙 둘을 뺐다(이전 설정 `config.before-ojak-hub-move-20261210.yml`). 110의 Ojak 앱·서비스(0.34.0)와 `~/.local/bin/aam-hub`는 남아 있다. `hub.json`·`hub-devices.json`·`hub-claims.json`과 옮겨 둔 plist는 2026-12-11에 지웠다(허브 신원과 기기 목록은 Mac mini에만 있다). 110을 다시 허브로 쓰려면 `aam-hub setup`부터 다시 한다.
- 구독 로그인은 옮기지 않았다(같은 refresh token을 두 기기에서 쓰면 서로 끊긴다). Mac mini에서 Claude·Codex에 새로 로그인하기 전까지 허브가 내주는 계정은 0개다.
- 확인(이 Mac → Cloudflare → Mac mini): 토큰 붙인 `healthz` 36회 연속 0.34.1, 토큰 없이 `healthz`·`accounts`·`approvals`·`claimsx`·`claims/../accounts` → 403, `POST /hub/v1/claims` → 201, 이 Mac `aam hub status` "닿아요".

## 알려진 한계
- **Cloudflare가 access token을 볼 수 있는 위치에 있다.** TLS가 Cloudflare에서 풀린다. refresh token과 API 키는 이 경로로 가지 않는다. 단 API 키 중계(0.37.0)는 모델 요청의 프롬프트·응답 전체가 Cloudflare를 지난다(키 값은 지나가지 않는다).
- **허브 주소는 인터넷에서 이름으로 보인다.** 서비스 토큰이 없으면 Cloudflare가 막지만, 서비스 토큰은 모든 기기가 같이 쓰고 초대 문자열에 들어 있다. 기기 하나가 털리면 그 기기의 기기 키와 서비스 토큰이 함께 나간다(기기 키는 `revoke`, 서비스 토큰은 Rotate).
- 폐기해도 이미 발급된 access token은 만료까지 유효하다. 즉시 차단하려면 해당 계정을 허브에서 다시 로그인한다.
- 허브·터널·Cloudflare 중 하나가 꺼지면 기기는 이미 받은 토큰이 만료될 때까지만 동작한다. API 키 중계는 그 사이 쓸 수 없다.
- 페어링 실패 잠금은 프로세스 메모리에만 있어 `serve`를 다시 시작하면 초기화된다.
- API 키 계정을 `native/` 경로에 올리면 키가 snapshot으로 나간다. 그래서 `native/`는 `listing.accounts`(구독)만 보고 `listing.api_accounts`는 일부러 보지 않는다(시험 `native_route_never_accepts_an_api_account_id_so_keys_cannot_leak`). 이 규칙을 건드리지 않는다.
- **승인 요청 경로는 인터넷에 열려 있다.** 누구나 요청을 만들 수 있지만(전체 20개·주소별 3개/10분·본문 4 KiB) 요청만으로는 아무것도 받지 못하고, 승인은 이미 붙은 기기나 허브가 새 PC 화면의 6자리를 직접 넣어야 한다. 6자리는 추측할 수 있는 길이라 승인하는 쪽의 틀린 시도를 잠그는 것이 방어선이다(기기별·`host`별 5번/10분). 남의 요청을 실수로 승인했다면 기기 목록에서 바로 폐기한다.
- 허브의 Access 확인은 헤더 유무뿐이다. cloudflared의 `access.required`를 빼면 서명 검증이 없다(같은 기기의 다른 프로그램이 `127.0.0.1:4030`에 헤더를 지어내 보낼 수 있다. 그래도 기기 키는 필요하다).

## 테스트
`~/.cargo/bin/cargo test -p aam-hub` — 승인 요청(생성→대기→승인→받아 감→두 번째 404, 틀린 비밀·만료·취소, 주소별·전체 429, 틀린 코드 5번 잠금, 공개 listener의 404, 파일에 평문 없음, `approvals`·`approve --json`), 설정 파일 왕복·예전 형식 거절, 코드 1회용·만료·잠금(Cloudflare가 적은 주소별), Access 헤더 없는 요청 거절, 401, 프록시 전달·Authorization 교체·Cloudflare 헤더 제거·상태/본문 보존·계정 거절, 예전 서비스 목록의 `auth` 기본값, `pair --json`·`info --json` 출력(서비스 토큰·키 해시 없음)과 `--json` 오류의 코드 꼬리. API 키 중계(`native/`가 API 계정 ID를 404로 거절·`api/`가 API ID만 받고 구독 ID는 404·`apiAccounts` 응답·예전 형식 Listing·3 MiB 본문과 느린 chunked 스트림 끝까지·Authorization 교체와 Cloudflare 헤더 차단·`submitted` 구분·동시 연결 32개 한도와 다른 경로 비기아)도 포함한다. 모두 loopback과 가짜 내부 listener만 쓴다. 주소·초대 문자열 규칙은 `cargo test -p aam-protocol hub`.
