# hub

## 개요
`aam-hub`(`crates/hub`)는 구독 로그인을 가진 기기(허브, 지금은 110 서버)의 `aam-service` 앞에서 다른 기기(devices)를 인증하는 작은 HTTP 프로그램이다. 기기는 1회용 코드로 한 번 등록하고, 이후 기기의 omp `auth-gateway`가 허브 주소를 broker로 써서 **access token만** 받는다. 설계: `docs/specs/2026-11-30-linux-and-device-hub.md`(2·3단계). API 키 중계·원격 배정·`claude` CLI 경로·Linux는 이 문서의 범위 밖이다.

## 보안 불변식
- **bind 규칙**: `serve`는 Tailscale 범위(IPv4 `100.64.0.0/10`, IPv6 `fd7a:115c:a1e0::/48`)가 아니면 시작하지 않는다. `0.0.0.0`·`::`·loopback·LAN 주소는 거절한다. 숨은 `--allow-loopback`은 시험과 이 기기 안 확인 전용으로 `127.0.0.1`만 허용한다. `--bind`를 비우면 `tailscale ip -4` 첫 줄(PATH 또는 `/Applications/Tailscale.app/Contents/MacOS/Tailscale`)을 쓰고 기본 포트는 4030이다.
- 허브 밖으로 나가는 것은 access token뿐이다. refresh token과 API 키는 나가지 않는다. 허브는 토큰을 직접 읽지 않고 `aam-service` 내부 listener(`/native/<id>/...`)로 요청을 전달만 한다. API 키 계정(`tool=="api"`)은 `hub.accounts` 목록에 없어 원격에서 보이지 않는다.
- 기기 키(32바이트 hex)와 페어링 코드는 sha256만 저장한다. 키 해시는 `devices` 출력에도 내지 않는다. 비교는 상수 시간이다. 코드는 `pair` 실행 터미널에 한 번만 나온다.
- 로그는 stderr에 사건당 한 줄(`hub pair device=<id>`, `hub revoke device=<id>`, `hub auth-failure reason=...`)만 남기고 IP·키·코드·이메일은 넣지 않는다. 인증 실패 로그는 5초에 한 줄이다. IP는 잠금 계산을 위해 메모리에만 둔다.
- 내부 listener 토큰(`AAM_HOME/bridge-native.token`)은 프록시할 때마다 읽고 들고 있지 않는다. 기기의 `Authorization`은 이 토큰으로 바뀌어 전달된다.
- 이미 출력이 시작됐을 수 있는 요청을 다른 계정으로 다시 보내지 않는다. 프록시는 요청 한 번을 한 계정에만 전달하고 재시도하지 않는다.

## 명령
| 명령 | 동작 |
|---|---|
| `aam-hub serve [--bind <ip[:port]>]` | bind 규칙을 검사하고 `hub.json`을 쓴 뒤 HTTP API를 연다 |
| `aam-hub pair [--name-hint <메모>]` | 10분짜리 1회용 코드(`ABCDE-FGHJK`)와 기기에서 실행할 `aam hub join http://<bind> <코드>`를 출력. `hub.json`이 없으면 실패 |
| `aam-hub devices [--json]` | 번호·이름·등록·마지막 사용·폐기 여부 |
| `aam-hub revoke <기기 번호>` | 폐기. 실행 중인 `serve`는 요청마다 파일을 다시 읽어 재시작 없이 적용 |

## 파일(`AAM_HOME`)
- `hub.json`: `{"version":1,"bind":"<ip>:<port>"}` — `serve`가 실제로 연 주소.
- `hub-devices.json`(0600): `{"version":1,"pending":[{"codeSha256","expiresAt"}],"devices":[{"id","name","keySha256","createdAt","lastSeenAt","revoked"}]}`. `hub-devices.lock`(flock)과 프로세스 mutex로 막고, 읽고 고쳐서 임시 파일에 쓴 뒤 rename한다. 형식이 깨졌으면 덮어쓰지 않고 `HUB_STATE_UNREADABLE`로 멈춘다. `lastSeenAt`은 기기당 1분에 한 번만 갱신한다.
- 기기 쪽 `hub-client.json`은 launcher(`aam hub join`)와 `aam-service`가 다룬다([launcher](launcher.md)).
- `hub.accounts` RPC(`aam-service`)가 허브에 계정 목록과 내부 포트를 준다. 허브는 2초만 캐시한다. 옛 서비스(`METHOD_NOT_FOUND`)나 연결 실패는 503 `HUB_SERVICE_UNAVAILABLE`이고, 옛 서비스일 때는 Ojak 업데이트를 안내한다.

## HTTP (`/hub/v1`, 평문, 전송 암호화는 WireGuard)
오류는 `{"error":{"code","message"}}`(한국어).

| 경로 | 인증 | 동작 |
|---|---|---|
| `GET /healthz` | 없음 | `{"ok":true,"version"}` |
| `POST /pair` | 코드 | `{"code","name"}` → `{"deviceId","token"}`. 코드는 1회용·10분. 틀림/만료/사용됨 403 `HUB_PAIR_REJECTED`, 같은 IP 10분 안 5회 실패 뒤 429 `HUB_PAIR_LOCKED` |
| `GET /accounts` | 기기 키 | `{"accounts":[{id,provider,identityKey,accountKey}]}` |
| `ANY /native/<accountId>/<rest>` | 기기 키 | `127.0.0.1:<nativePort>/native/<accountId>/<rest>?<쿼리>`로 전달. 목록에 없는 계정은 404 `HUB_ACCOUNT_UNAVAILABLE`, 서비스·listener 불가는 503 |
기기 키가 없거나 모르거나 폐기됐으면 401 `HUB_DEVICE_UNAUTHORIZED`.

서버 한도: 동시 연결 64(넘으면 503 `HUB_BUSY`), 요청 머리 16 KiB, 본문 1 MiB, 요청 수신 30초, 내부 listener 응답 대기 45초(snapshot long-poll 최대 25초). 프록시는 `Connection: close`로 내부에 요청하고 응답 머리의 hop-by-hop 헤더만 빼고 본문을 EOF까지 버퍼 없이 흘린다. 요청 본문은 Content-Length만 받는다(chunked는 411). 경로 조각의 `.`·`..`·빈 조각은 400이다.

## 알려진 한계
- 폐기해도 이미 발급된 access token은 만료까지 유효하다. 즉시 차단하려면 해당 계정을 허브에서 다시 로그인한다.
- 허브가 꺼지면 기기는 이미 받은 토큰이 만료될 때까지만 동작한다.
- 허브 인증은 Ojak 기기 키 한 겹이다. Tailscale grants로 허브 포트에 들어올 기기를 제한하는 것은 운영자가 한다.
- 페어링 실패 잠금은 프로세스 메모리에만 있어 `serve`를 다시 시작하면 초기화된다.

## 테스트
`~/.cargo/bin/cargo test -p aam-hub` — bind 규칙, 코드 1회용·만료·잠금, 401, 프록시 전달·Authorization 교체·상태/본문 보존·계정 거절. 모두 loopback과 가짜 내부 listener만 쓴다.
