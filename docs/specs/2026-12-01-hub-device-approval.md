---
created: 2026-12-01
status: in-progress
direction: approve-new-devices-from-a-joined-device
---
# 기기 허브: 새 기기를 승인 코드로 붙이기

## 왜
지금은 새 PC를 붙일 때마다 허브(110)에서 `aam-hub pair`로 초대 문자열을 만들어 새 PC로 옮겨야 한다. 사용자는 110에 갈 일이 없어야 하고 긴 문자열도 옮기지 않아야 한다. 사용자 결정(2026-12-01): TV 로그인처럼 **새 PC에 코드가 뜨고, 이미 붙은 기기에서 승인**하는 방식(B).

## 흐름
1. 새 PC의 Ojak: 연결 › 기기 허브에 허브 주소(`ojak-hub.lapal.ai`)를 넣고 [연결 요청]. 화면에 6자리 코드가 뜬다.
2. 이미 붙은 기기(또는 허브 자신)의 Ojak: 연결 › 기기 허브 › [새 기기 승인]에 그 6자리를 넣고 [승인].
3. 새 PC가 승인을 알아채고 기기 키와 서비스 토큰을 받아 `hub-client.json`을 쓴다. 초대 문자열로 붙인 것과 결과가 같다.

초대 문자열 방식은 그대로 둔다(보조 경로).

## 서비스 토큰 문제와 해결
새 PC는 아직 Cloudflare 서비스 토큰이 없어 허브에 닿지 못한다. 승인 요청 경로만 토큰 없이 연다.
- Cloudflare Access: `ojak-hub.lapal.ai/hub/v1/claims` 경로에 **Bypass(Everyone)** 애플리케이션을 더한다. Access는 가장 구체적인 경로의 앱을 적용한다([Application paths](https://developers.cloudflare.com/cloudflare-one/access-controls/policies/app-paths)). 나머지 경로는 기존 Service Auth 그대로다.
- cloudflared ingress: 같은 호스트의 `path: ^/hub/v1/claims(/[0-9a-f]{32})?$` 규칙을 기존 규칙보다 **앞에** 두고 `http://127.0.0.1:4031`로 보낸다(`access.required` 없음, Bypass는 JWT를 주지 않는다). 나머지는 지금처럼 4030 + `access.required`.
- `aam-hub serve`는 4031에 **승인 요청 전용** listener를 하나 더 연다(127.0.0.1만). 이 listener는 아래 공개 경로 셋만 받고 나머지는 404다.

서비스 토큰과 기기 키는 승인된 요청에만, 그 요청을 만든 PC(요청 비밀을 가진 쪽)에게, 한 번만 간다.

## 허브 API

### 공개(4031, Access 없음)
- `POST /hub/v1/claims` `{"name": "<1~60자>"}` → 201 `{"claimId": "<32 hex>", "secret": "<43자 base64url>", "code": "<6자리 숫자>", "expiresAt": <ms>}`
  - 10분 유효. 대기 중인 요청은 전체 20개까지, 같은 `CF-Connecting-IP`(없으면 소켓 주소)에서 10분에 3개까지(넘으면 429 `HUB_CLAIM_LIMITED`).
  - 코드는 대기 중인 요청끼리 겹치지 않는다.
- `GET /hub/v1/claims/<claimId>` + `Authorization: Bearer <secret>` →
  - 대기 중: 200 `{"state":"pending","expiresAt":<ms>}`
  - 승인됨: 200 `{"state":"approved","deviceId","token","url","accessClientId","accessClientSecret"}`. **이 응답을 만들 때 기기를 등록한다**(기기 키는 이때 처음 만든다, 저장은 해시만). 응답이 도중에 끊길 수 있으므로 요청은 남겨 두고(만료를 최소 2분 뒤로 늘림), 다시 받으면 쓰인 적 없는 이전 기기를 지우고 새 키를 준다.
  - 모르는 ID·틀린 비밀·만료·거절·받았다고 알린 뒤: 모두 404 `HUB_CLAIM_NOT_FOUND`(구분하지 않는다). 비밀 비교는 상수 시간.
- `DELETE /hub/v1/claims/<claimId>` + Bearer secret → 204. 받아 가기 전이면 취소, 받아 간 뒤면 "받았다"는 알림(요청만 지우고 기기는 남김). 모르면 404. 새 PC는 `hub-client.json`을 쓴 뒤 이 알림을 보낸다. 알림이 없던 요청이 만료되면 한 번도 쓰이지 않은 기기만 함께 지운다.
- 모든 응답에 `x-ojak-hub` 표시. 본문 4 KiB 제한.

### 인증(4030, Access + 기기 키)
- `GET /hub/v1/approvals` → `{"claims":[{"name","createdAt","expiresAt"}]}`. 코드는 **보여 주지 않는다**(승인하는 사람이 새 PC 화면의 코드를 직접 넣어야 한다).
- `POST /hub/v1/approvals` `{"code":"123456"}` → 200 `{"name": "<요청 기기 이름>"}` | 404 `HUB_CLAIM_NOT_FOUND` | 429 `HUB_CLAIM_LOCKED`(승인하는 기기마다 10분에 틀린 코드 5번).

### 저장
요청은 `AAM_HOME/hub-claims.json`(0600, 기존 `Store`와 같은 잠금·원자 쓰기)에 `id`, `secret` 해시, `code` 해시, `name`, `created_at`, `expires_at`, `approved`, 요청 주소 해시만 둔다. 기기 키는 승인된 요청을 받아 갈 때 만들므로 평문이 디스크에 남지 않는다. CLI(`aam-hub approve`)와 `serve`가 같은 파일을 쓴다.

### CLI
- `aam-hub serve [--port 4030] [--claim-port 4031]`
- `aam-hub approvals [--json]`, `aam-hub approve <code> [--json]` — 허브 기기 자신이 승인할 때.

## 기기 쪽
- 새 PC: `aam hub request --url <주소> [--name <이름>] [--json]`. 요청을 만들고 코드를 출력한 뒤 3초마다 조회해, 승인되면 `hub-client.json`을 쓰고 끝낸다. 만료·취소·실패면 오류 코드로 끝난다. `--json`이면 stdout에 한 줄씩 `{"event":"code","code","expiresAt"}` → `{"event":"joined","deviceId","url"}`. 주소는 `https://ojak-hub.lapal.ai`처럼 `https://`를 빼고 넣어도 받는다. 이미 붙어 있으면 `HUB_ALREADY_JOINED`.
- 붙은 기기: 서비스 RPC `hub.approvals`(→ `GET /hub/v1/approvals`), `hub.approve {code}`(→ `POST /hub/v1/approvals`). 기존 허브 요청 도우미(기기 키·서비스 토큰 헤더, 표시 헤더 확인)를 쓴다.
- 허브 기기: 앱이 `aam-hub approvals --json`/`approve`를 부른다.

## 위협과 대응
- 누구나 승인 요청을 만들 수 있다 → 요청만으로는 아무것도 못 받는다. 승인은 이미 붙은 기기만 하고, 새 PC 화면의 6자리를 직접 넣어야 한다.
- 남의 요청을 실수로 승인 → 승인 화면은 코드를 보여 주지 않고 사용자가 자기 화면의 코드를 넣는다. 승인 뒤 기기 이름을 보여 주고, 기기 목록에서 바로 지울 수 있다.
- 승인된 결과를 남이 가로챔 → 받아 가려면 요청을 만든 PC만 가진 비밀이 필요하다.
- 공개 경로 남용 → 주소별·전체 개수 제한, 본문 제한, 짧은 만료.
- 공개 경로는 허브 주소가 인터넷에 열려 있다는 기존 한계를 바꾸지 않는다. Access Bypass는 `/hub/v1/claims`만 덮는다.

## 남은 결정
- 없음. 다른 사람 기기는 붙이지 않는다는 전제(본인 기기 전용)는 그대로다.
