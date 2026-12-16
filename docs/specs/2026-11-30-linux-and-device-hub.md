---
created: 2026-11-30
status: in-progress
impact_size: large
direction: single-hub-token-vending
scope: linux-port + same-user-multi-device
---

# Linux 지원과 기기 허브 (한 번 로그인, 모든 기기 사용)

상태: 2·3단계 일부를 구현했다(0.32.0, 아래 §9). 4단계(API 키 중계)는 0.37.0에서 구현했다(§9). 1단계(Linux 헤드리스)는 0.38.0에서 구현했다(§9). 5단계(`claude` CLI)는 2026-12-16 검토 끝에 **구현하지 않기로 했다**(§10 "결정됨"). 기기와 허브 사이 연결은 2026-12-01에 Tailscale에서 **Cloudflare Tunnel + Access 서비스 토큰**으로 바꿨다(§5 "연결 방식 결정"). 110 서버에는 아직 설치하지 않았고, 실제 Access 정책 뒤에서와 실제 계정으로 기기 사이 토큰 발급을 확인하지 않았다. 아래 "확인된 사실"은 2026-11-30에 공식 문서와 이 저장소 코드로 확인한 것이고, "미검증"은 실측해야 한다.

## 1. 쉽게 보는 방향

- Ojak을 Ubuntu·Debian에서도 쓴다.
- 계정 로그인과 API 키 등록은 **허브 한 대(110 서버)** 에서만 한다. 다른 기기는 허브에서 받은 초대 문자열로 한 번 등록하면 계정이 따라온다. 기기에는 Ojak 말고 따로 깔 것이 없다.
- 허브는 "출입증 발급소"다. 진짜 열쇠(refresh token·API 키)는 허브 밖으로 나가지 않는다. 기기는 곧 만료되는 access token만 받아 AI 공급자와 직접 통신하고, API 키가 필요한 요청(구독 한도가 바닥나 API 크레딧으로 넘어갈 때)은 **요청 본문을 허브에 보내 허브가 대신 공급자에 보낸다**(0.37.0, §9 4단계). 이때 프롬프트가 Cloudflare를 지나간다.
- 같은 사용자 본인의 기기만 대상이다. 다른 사람과 계정을 나눠 쓰는 기능이 아니다.

## 2. 범위

포함:

- Linux 포트: Ubuntu 22.04 이상, Debian 12 이상, x64·arm64. 서비스·CLI만(헤드리스). **데스크톱 앱은 0.38.0 범위 밖**이다(결정 2026-12-13).
- 허브: 110 서버(macOS)에만 설치하는 별도 프로그램 `aam-hub`(제품명 Ojak Hub, 같은 저장소의 `crates/hub`)가 등록된 기기에 access token을 발급한다.
- omp에서 Claude 모델과 OpenAI 모델(구독 로그인)을 쓰는 경로.
- API 키(Anthropic·OpenAI)를 허브가 대신 요청하는 경로.

제외:

- `codex` CLI를 구독으로 직접 실행하는 경로. 공식 문서가 같은 `auth.json`을 여러 기기에서 쓰지 말라고 하고, 사용자가 필요 없다고 정했다(2026-11-30). 지금처럼 기기마다 로그인한다.
- 인증 정보를 기기마다 복사·동기화하는 방식, AWS Secrets Manager를 주 저장소로 쓰는 방식(§3 참고).
- 다른 사용자와의 계정 공유, 팀 기능.

원본 `claude` CLI가 허브 구독 계정을 쓰게 하는 경로(§9의 5단계)도 제외한다(2026-12-16 검토, §10 "결정됨").

## 3. 확인된 사실과 근거

| 사실 | 근거 |
|---|---|
| Claude는 Linux에서 인증 정보를 `~/.claude/.credentials.json`(0600)에 둔다. 이 파일을 읽는 코드는 이미 있다(`crates/adapters/src/access_claude.rs`). | [Claude Code Authentication](https://code.claude.com/docs/en/authentication#credential-management) |
| Claude refresh token은 한 번 쓰면 새 값으로 바뀐다("A refresh token works once, because the exchange replaces it"). | [Claude Code env-vars](https://code.claude.com/docs/en/env-vars) |
| Codex 구독 로그인은 "Do not share the same file across concurrent jobs or multiple machines". 다른 기기가 먼저 갱신하면 재로그인이 필요하다. | [Codex CI/CD auth](https://developers.openai.com/codex/auth/ci-cd-auth/), [openai/codex#9634](https://github.com/openai/codex/issues/9634) |
| omp auth broker는 refresh token의 유일한 작성자다. 클라이언트는 refresh가 가려진 snapshot을 받고, 만료되면 broker에 갱신을 요청한다. 기기 간 전송 보안은 운영자(Tailscale·WireGuard·TLS 프록시)에게 맡긴다. | [omp auth-broker-gateway](https://github.com/can1357/oh-my-pi/blob/main/docs/auth-broker-gateway.md) |
| broker의 직접 클라이언트는 신뢰 대상이다. snapshot에 access token과 **저장된 API 키**가 그대로 들어간다. client account pool은 권한 격리가 아니다. | 같은 문서, `docs/specs/2026-09-21-omp-auth-broker-hub.md` §2 |
| `claude setup-token`은 1년짜리 토큰을 만들고 `CLAUDE_CODE_OAUTH_TOKEN`으로 쓴다. Remote Control과 claude.ai connector는 쓸 수 없다. 이 변수로 넣은 토큰은 세션 동안 바뀌지 않는다. | [Claude Code Authentication](https://code.claude.com/docs/en/authentication#generate-a-long-lived-token) |
| 지금 Ojak은 `CLAUDE_CODE_OAUTH_TOKEN`·`CODEX_ACCESS_TOKEN`을 `AUTH_OVERRIDE_CONFLICT`로 막는다. | `crates/adapters/src/safety.rs` 테스트 |
| 지금 Ojak 브릿지는 refresh token을 복사·저장·재발급하지 않고, 공식 CLI가 갱신한 access token과 만료 시각만 메모리에서 중개한다. 내부 listener는 `127.0.0.1`에만 묶인다. | `docs/domains/omp-bridge.md` |
| API 키 저장은 macOS Keychain과 Windows 자격 증명 관리자만 지원하고 다른 OS는 거부한다. | `crates/adapters/src/api_credit.rs` |
| macOS 서비스 상주는 LaunchAgent다. 코드 전체에 `target_os = "linux"` 분기가 없다. | `crates/launcher/src/install.rs`, 저장소 검색 |

설계 원칙의 근거: refresh token 갱신은 한 곳에서([RFC 9700](https://www.rfc-editor.org/rfc/rfc9700)), 기기에는 짧게 사는 자격 증명만([OWASP Secrets Management](https://cheatsheetseries.owasp.org/cheatsheets/Secrets_Management_Cheat_Sheet.html)), 네트워크는 기본 차단 후 기기 단위 허용([Tailscale grants](https://tailscale.com/docs/features/access-control/grants)).

## 4. 구조

```mermaid
flowchart LR
  subgraph HUB["허브: 110 서버"]
    C["cloudflared<br/>Access JWT 검증"]
    N["aam-hub (새 프로그램)<br/>127.0.0.1에만 listen<br/>기기 인증·계정 필터·발급 기록"]
    C --> N
    S["aam-service (지금 그대로)<br/>127.0.0.1·로컬 소켓만<br/>토큰·API 키·배정 정본"]
    N -->|"로컬 RPC"| S
  end
  subgraph DEV["기기: 맥북 · Ubuntu · Debian"]
    B["Ojak 브릿지 127.0.0.1:4020"]
    O["omp"] --> B
  end
  CF["Cloudflare<br/>Access: 서비스 토큰"]
  B -->|"HTTPS: access token 요청"| CF
  CF -->|"터널"| C
  B -->|"구독 요청은 직접"| P["Anthropic / OpenAI"]
  S -->|"API 키 gateway"| P
```

- **`aam-hub`는 기기 접속 처리만 한다.** 기기 인증, 기기별 계정 필터, 발급 기록이 전부다. 토큰과 키를 직접 읽지 않고 같은 기기의 `aam-service`에 넘긴다. 인터넷 쪽 접속은 cloudflared가 받는다. (그림의 배정·사용량 보고와 API 크레딧 중계는 아직 없다. §9)
- **`aam-service`는 바뀌지 않는 원칙을 지킨다.** 지금처럼 loopback과 로컬 소켓에만 열린다. 계정 등록·로그인·갱신도 지금 방식(공식 CLI·omp broker가 원래 저장소에서 갱신) 그대로다. 허브용으로 새로 생기는 것은 로컬 RPC 몇 개뿐이다.
- **기기**의 Ojak은 "허브 연결 모드"로 동작한다. 로컬에 계정을 등록하지 않고, 계정별 omp gateway의 인증 소스를 로컬 네이티브 소스 대신 허브로 돌린다. omp와 `ojak-*` 공급자 표, `bridge.token`은 지금과 같다.
- 구독 요청은 기기의 gateway가 공급자로 직접 보낸다. 허브에는 계정마다 20초쯤에 한 번 짧게 물어 access token이 바뀌었는지 본다(§6).
- API 키 요청만 허브를 거친다. 키는 만료되지 않아 유출 피해가 크고, 구독을 다 쓴 뒤의 예비 경로라 양이 적다.

### 별도 프로그램으로 나누는 이유

- 네트워크에 열리는 코드가 `crates/hub` 하나로 모여 보안 검토 범위가 작다. 허브를 설치하지 않은 기기에는 네트워크 listener 코드가 아예 깔리지 않는다.
- 배포 대상이 다르다. `aam-hub`는 110 서버 한 대에만 설치한다.
- 별도 저장소로는 나누지 않는다. 토큰 발급(`bridge_native.rs`), API 키 중계(`bridge_api_key.rs`), 배정, 계정 DB가 모두 `crates/service`에 있고, 허브와 기기가 같은 `crates/protocol` 규약을 같은 버전으로 써야 하기 때문이다.
- 허브를 독립 제품으로 내놓거나 규약이 안정돼 따로 릴리스해도 될 때 `crates/hub`를 그대로 들어내 저장소를 나눈다.

## 5. 보안 불변식

1. refresh token과 API 키는 허브 밖으로 나가지 않는다. 원격 listener의 어떤 응답에도 넣지 않는다. API 키 계정(`tool == "api"`)은 원격 snapshot에서 뺀다.
2. 기기는 access token을 디스크에 쓰지 않는다. 메모리에만 둔다.
3. `aam-hub`는 `127.0.0.1`에만 묶는다. 밖에서 들어오는 길은 같은 기기의 cloudflared 하나이고, 그 호스트 이름에는 Cloudflare Access의 Service Auth 정책이 걸려 있어야 한다. `0.0.0.0`·LAN 주소로 열지 않는다. `aam-service`에는 원격 listener를 추가하지 않는다.
4. 기기 인증은 두 겹이다. Cloudflare Access 서비스 토큰(모든 기기 공용, 인터넷에서 허브를 가린다)과 Ojak 기기 키(기기마다 다르고 기기 단위로 폐기). cloudflared가 Access JWT를 검증하고(`access.required`), 허브는 그 헤더가 없는 요청을 받지 않는다.
5. 기기 키는 1회용·짧은 수명의 페어링 코드로 발급한다. 기기는 OS 보안 저장소에 두고, 허브는 해시만 저장한다. 기기 단위로 폐기할 수 있다.
6. 기기가 쓸 수 있는 계정은 허브가 응답을 만들 때 거른다. omp의 client account pool에 의존하지 않는다.
7. 기존 규칙을 그대로 지킨다: 사용자 환경의 API 키·base URL·auth helper는 `AUTH_OVERRIDE_CONFLICT`로 멈춘다. 토큰·이메일·프롬프트를 로그·오류·진단에 넣지 않고 기기와 계정은 sha256 앞부분으로만 가리킨다.
8. lease는 불확실하면 슬롯을 유지한다. 허브와 끊겼다고 타임아웃만으로 풀거나 다른 계정으로 재시도하지 않는다.

알려진 한계:

- 기기를 폐기해도 이미 받은 access token은 만료까지 유효하다. 즉시 차단이 필요하면 해당 계정을 허브에서 다시 로그인한다.
- 허브가 털리면 모든 계정이 노출된다. 허브는 FileVault를 켜고 비밀을 Keychain에 두며, 기기별 발급 기록을 남긴다.
- Cloudflare는 지나가는 access token을 볼 수 있다(TLS가 Cloudflare에서 풀린다). refresh token과 API 키는 이 경로로 가지 않는다.
- 서비스 토큰은 모든 기기가 같이 쓰고 초대 문자열에 들어 있다. 기기 하나가 털리면 서비스 토큰도 함께 나간 것으로 보고 Rotate한다.

### 연결 방식 결정 (2026-12-01, 사용자 확정: Cloudflare Tunnel + 서비스 토큰)

처음에는 Tailscale로 구현했다(허브가 tailnet 주소에만 bind). 사용자 기기가 맥북·Windows PC 여러 대·라즈베리파이·인니 서버로 흩어져 있어, 전부에 Tailscale을 깔고 로그인하는 것은 없애려던 "기기마다 로그인"을 다른 로그인으로 바꾸는 셈이라 바꿨다.

| 방식 | 기기마다 할 일 | 어디서나 접속 | 보안 | 판단 |
|---|---|---|---|---|
| Tailscale | 설치 + 로그인 | 됨 | 허브가 인터넷에 보이지 않음. 기기 신원 + 기기 키 | 제외(기기 수고) |
| **Cloudflare Tunnel + Access 서비스 토큰** | 없음 | 됨 | 허브 호스트 이름이 인터넷에 보임. 서비스 토큰 + 기기 키. Cloudflare가 access token을 볼 수 있음 | **채택** |
| 기존 한국↔인니 WireGuard + 집 LAN | 없음 | 안 됨 | 강함 | 제외(밖에서 못 씀) |
| SSH 터널 | 기기마다 SSH 키·cloudflared | 됨 | 강함 | 제외(설정이 가장 번거로움) |

근거: 110 서버에 cloudflared가 이미 상주하고 `ssh.lapal.ai`·`delivery.lapal.ai`가 같은 터널을 쓴다. 서비스 토큰은 `CF-Access-Client-Id`·`CF-Access-Client-Secret` 두 요청 헤더로 인증하고, 정책 Action이 Service Auth여야 로그인 화면 대신 토큰만으로 통과한다([Service tokens](https://developers.cloudflare.com/cloudflare-one/access-controls/service-credentials/service-tokens/)). Access를 통과한 요청에는 `Cf-Access-Jwt-Assertion`이 붙고 cloudflared가 `originRequest.access`로 서명·AUD를 검증할 수 있다([Origin parameters](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/configure-tunnels/cloudflared-parameters/origin-parameters/), [Application token](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/authorization-cookie/application-token/)).

이 결정으로 생긴 설계:

- omp gateway는 broker 요청에 헤더를 더할 수 없다(`OMP_AUTH_BROKER_URL`·`_TOKEN`뿐, omp v19.4.0 `auth-broker/client.ts`). 그래서 기기의 `aam-service`가 gateway와 허브 사이에서 서비스 토큰과 기기 키를 붙여 대신 넘긴다. 기기 키와 서비스 토큰은 gateway 프로세스에 가지 않는다.
- Cloudflare가 대신 만든 응답(Access 거절, 터널 오류)을 허브의 답과 구분하려고 허브의 모든 응답에 `x-ojak-hub` 표시를 붙인다. 표시 없는 401·403은 "기기 폐기"가 아니다.
- 등록은 주소·코드·서비스 토큰을 한 줄에 담은 초대 문자열로 한다. 기기에서 사용자가 넣는 것은 여전히 한 번이다.

### 허브 위치 결정 (2026-12-01, 사용자 확정: 110 서버)

후보 셋을 비교해 110 서버(`mbpserver`, 한국 집)로 정했다. 측정은 2026-12-01 한국 KT 회선의 개발 Mac에서 했다.

| 후보 | 확인한 사실 | 판단 |
|---|---|---|
| **110 서버** (MacBook Pro M1, 16GB, macOS 26.5) | SSH 접속됨, 37일 연속 가동, 잠자기 꺼짐, 디스크 130GB 여유, 개발 Mac에서 ping 6ms, Anthropic API 연결 0.01초. 운영 DB·서비스가 이미 여기 있고 재시작·로그·배포 절차가 있다. macOS라 지금 코드로 허브를 올릴 수 있다. | **채택** |
| 인니 lio (Linux) | 확인 시점에 Cloudflare 터널·LAN 모두 SSH 응답 없음(같은 사무실의 pi5·pi4는 접속됨). 한국↔인니 터널 지연 약 120~128ms. 인니 회선(Starlink·IndiHome)이 함께 끊기면 터널도 끊긴다(`home-network-audit/site-to-site-vpn/README.md`). Linux라 §7이 끝나야 허브가 된다. | 제외. 허브가 끊기면 모든 기기가 멈춘다 |
| EC2 (서울) | 트래픽 요금은 사실상 0이다(허브는 토큰만 내보내고, 인터넷 전송은 월 100GB 무료). 고정비는 서버·디스크·공인 IPv4로 월 약 $20(추정, 요금표 재확인 필요). Linux라 §7이 먼저 필요하고, 계정 로그인이 데이터센터 IP에서 나간다. | 보류. Linux 포트 뒤 필요하면 옮긴다(`crates/hub`가 별도 프로그램이라 이전이 쉽다) |

110 서버에서 보완할 것:

- **FileVault가 꺼져 있다.** 켜면 재부팅 뒤 누군가 직접 비밀번호를 넣어야 서버가 올라온다. 원격 복구(`delivery.lapal.ai/desktop`)와 충돌하므로 켤지는 따로 정한다. 켜지 않는 동안에는 비밀을 Keychain에만 두는 것이 유일한 저장 보호다.
- **cloudflared는 이미 상주한다**(2026.6.1, `system/com.cloudflare.cloudflared`). ingress 한 줄과 Access 애플리케이션·서비스 토큰을 더하면 된다(`docs/domains/hub.md` "운영 설정"). `access.required`를 쓰는 ingress는 지금 설정에 없다.
- 인니 기기는 허브까지 약 120ms다. 토큰 발급 때만 거치므로 영향은 작을 것으로 보지만 실측하지 않았다.

## 6. 트래픽과 장애

- 기기의 `aam-service`가 허브 계정마다 20초쯤에 한 번 허브에 짧게 묻는다(omp gateway의 long-poll을 기기 안에서 재운 뒤 요청 한 번으로 바꾼다). 허브와 Cloudflare에 긴 연결을 걸지 않는다. 계정 목록은 1분에 한 번 묻는다. 요청 수는 대략 `기기 수 × 허브 계정 수 × 분당 3`이다.
- 호출 한도는 계정 단위라 허브를 둬도 AI 호출 수는 같다. 갱신 호출은 기기 수만큼에서 계정당 한 번으로 줄어든다.
- 허브가 꺼지면 이미 받은 토큰이 만료될 때까지 구독 요청은 계속된다. API 키 요청과 새 배정은 멈춘다. 연결이 돌아오면 자동으로 이어진다.
- 허브가 모든 기기의 배정과 사용량을 보므로, 지금 `docs/spec.md`의 "다른 기기의 사용은 통제하지 못한다"는 한계가 등록된 기기에 한해 풀린다.

## 7. Linux 포트 작업

> **구현(0.38.0, 2026-12-13).** 아래 표의 "할 일"은 다음과 같이 구현·결정했다. 서비스 상주 = `systemd --user` 유닛 `aam-service.service`(`loginctl enable-linger`는 안내만), 프로세스 감시 = `/proc`(starttime + `boot_id`), 비밀 저장 = **Linux에서는 로컬 API 키를 저장하지 않는다**(키링·0600 파일 모두 만들지 않음, 허브 API 키 중계가 대신한다. `hub-client.json`은 0600 파일), Claude 인증 = `~/.claude/.credentials.json`, 설치·배포 = tarball + `install.sh`(`.deb` 없음, 22.04 러너 빌드 + 22.04·Debian 12 컨테이너 실행 게이트), omp = 호환 포크 Linux 자산(`omp-v2-linux-{x64,arm64}`), 데스크톱 앱 = 범위 밖. 아래 "결정 필요"의 키링 없는 서버 0600 파일 질문은 "허용하지 않는다"로 닫았다.

| 영역 | 할 일 |
|---|---|
| 서비스 상주 | `systemd --user` 유닛 등록·재시작. 로그아웃 뒤에도 돌려면 `loginctl enable-linger` 안내 |
| 프로세스 감시 | `/proc` 기반 구현(지금은 libproc·Win32) |
| 비밀 저장 | 기기 키와 로컬 API 키를 Secret Service(libsecret)에 저장. 키링이 없는 서버는 §10의 결정에 따름 |
| Claude 인증 읽기 | `.credentials.json` 경로를 Linux에서 켬(코드 있음) |
| 설치·배포 | `install.sh` Linux 분기, `.deb`, CI에 Linux x64·arm64 빌드와 테스트 추가 |
| omp fork | `integrations/client-forks`의 omp를 Linux용으로 빌드 |
| 데스크톱 앱 | webkit2gtk와 AppIndicator 트레이. 헤드리스는 CLI와 서비스만 |

허브는 110 서버(macOS)에 둔다(§5 허브 위치 결정). Linux에서 허브를 돌리는 것은 이번 범위가 아니며, EC2로 옮길 때 다시 다룬다.

## 8. 함께 바꿔야 하는 곳

- 새 crate `crates/hub`(실행 파일 `aam-hub`): loopback listener, 기기 표(키 해시), 페어링, 기기별 계정 허용 목록, 발급 기록. 워크스페이스 `default-members`와 CI에 추가한다. 110 서버에서는 LaunchAgent로 상주시킨다.
- 프로토콜: 허브↔기기 규약과 허브↔서비스 로컬 RPC(계정별 access token 조회, 원격 배정, 사용량 보고)를 `crates/protocol`에 둔다.
- 서비스: 위 로컬 RPC와 기기 쪽 "허브 연결 모드"(gateway 인증 소스를 허브로)만 추가한다(`crates/service`). `logs/bridge.log` 형식을 바꾸면 `apps/desktop/src-tauri/src/main.rs` 파서도 고친다.
- CLI: 허브에서 `aam-hub setup`·`serve`·`pair`·`devices`·`revoke`, 기기에서 `aam hub join`·`leave`·`status`.
- 데스크톱: 허브 상태, 기기 목록과 폐기, 기기에서는 "허브 연결됨" 표시.
- 문서: `docs/spec.md`의 다른 기기 한계 서술, `docs/domains/*`, `docs/release-policy.md`의 OS별 검증 게이트에 Linux 추가.
- 버전: 기능 추가이므로 minor를 올린다.

## 9. 단계

1. **Linux 포트**: **구현(0.38.0)**. 헤드리스 Linux(Ubuntu 22.04+/Debian 12+, x86_64·aarch64)에서 서비스·CLI·shim·omp 브릿지가 동작하고 허브에 붙는다. 실기 검증은 Ubuntu 24.04 x86_64 한 대이고(22.04 컨테이너로 빌드한 바이너리), aarch64·Debian 12는 CI 게이트로만 확인한다. 데스크톱 앱은 없다. 사용자 결정으로 2·3단계 뒤로 미뤘던 단계다(2026-12-01).
2. **`aam-hub`와 기기 등록**: 구현(0.32.0). `crates/hub`, loopback listen + Cloudflare Access 확인, 초대 문자열 페어링, 폐기, 기기 쪽 `aam hub join|leave|status`. 발급 기록은 stderr의 사건 로그(등록·폐기·인증 실패)까지만 있고 계정별 발급 내역은 남기지 않는다.
3. **omp 구독 경로**: 일부 구현(0.32.0). 기기 gateway가 허브에서 access token을 받아 Claude·OpenAI 모델을 호출한다. **배정과 사용량을 허브로 모으는 부분은 미구현**이다(기기는 허브 계정의 한도를 모른 채 고르고, 허브는 기기의 사용을 보지 못한다).
4. **API 키 중계**: 구현(0.37.0). 허브가 `GET /hub/v1/accounts`에 `apiAccounts`(구독 `accounts`와 별개 배열)를 더하고, `POST /hub/v1/api/<id>/<경로>`가 모델 요청을 허브 서비스의 `/relay/<id>/<경로>`(허브의 키 gateway)로 중계한다. 기기는 gateway 없이 허브 API 키를 후보로만 올리고(기기 자신의 키가 먼저), 응답 스트림을 loopback 어댑터로 기존 응답 처리에 태운다. 금액·월 상한·키 거절·잔액 소진 판정의 정본은 허브다. 허브·기기 모두 0.37.0이어야 하며 어느 쪽이 0.36.x면 API 계정 0개로 동작한다. 재시도는 "보내기 전 실패"와 허브가 `submitted:false`로 보장한 거절에서만 다음 후보로 넘어가고, 그 밖의 이상은 실행 결과 불명으로 끝낸다. `native/` 경로는 API 키 계정 ID를 받지 않는다(서비스의 `/native/<API 키 계정>`이 키를 내주므로).
5. **`claude` CLI**: **하지 않기로 결정**(2026-12-16). 허용되는 방식이 없다(§10 "결정됨").

각 단계는 앞 단계 없이 배포해도 기존 동작을 깨지 않아야 한다. `hub-client.json`이 없는 기기와 `aam-hub`를 띄우지 않은 기기는 0.31.0과 같게 동작한다.

구현하며 스펙에서 달라진 점:

- §8의 "허브↔서비스 로컬 RPC(계정별 access token 조회)"는 만들지 않았다. 허브는 토큰을 읽지 않고, 서비스의 기존 내부 listener(`/native/<계정>`)로 요청을 그대로 넘긴다. 서비스에 추가한 RPC는 계정 목록 `hub.accounts` 하나다.
- 기기는 "허브 연결 모드"로 바뀌지 않는다. 지금 로그인을 그대로 두고 허브 계정을 더하며, 같은 계정은 이 기기 쪽이 이긴다(§10의 결정).
- 기기 키와 서비스 토큰은 지금 `hub-client.json`(사용자 전용 권한)에 둔다. 불변식 5의 "OS 보안 저장소"는 아직 지키지 못한다. 허브의 서비스 토큰도 `hub.json`(사용자 전용 권한)에 있다.
- `aam-hub`는 앱 번들에 넣지 않았다(`scripts/build.mjs`는 `aam`·`aam-service`만 묶는다). 110 서버 설치 방법과 LaunchAgent 등록은 정해지지 않았다.
- 기기의 gateway는 허브에 직접 가지 않고 기기의 `aam-service`를 거친다(위 "연결 방식 결정").
- API 키 중계(0.37.0)는 §5 불변식 1을 그대로 지킨다(키는 허브 밖으로 나가지 않는다). 대신 모델 요청 본문이 Cloudflare를 지난다. 기기의 사용 줄(`bridge.log`)은 기기에도 남지만 금액은 허브 서비스의 ledger에만 쌓인다.

## 10. 미검증·결정 필요

미검증(구현 전에 실측):

1. `CLAUDE_CODE_OAUTH_TOKEN`으로 넣은 짧은 access token이 긴 `claude` 세션 도중 만료되면 어떻게 되는지. 공식 문서상 세션 동안 바뀌지 않는다. 안 되면 계정당 `setup-token`(1년) 방식으로 간다.
2. 허브 발급 토큰을 `AUTH_OVERRIDE_CONFLICT` 예외로 인정할 방법. Ojak이 직접 넣은 것과 사용자 환경에 있던 것을 구분할 수 있어야 한다.
3. Claude·OpenAI access token의 실제 수명과, 허브에서 받은 토큰을 다른 기기 IP에서 쓸 때 공급자가 거절하지 않는지.
4. 기기 gateway의 인증 소스를 원격 허브로 돌렸을 때 omp long-poll·refresh·block 규약이 그대로 맞는지. 2026-12-01에 실제 cloudflared quick tunnel로 등록·상태 조회·폐기와 요청·응답 헤더 보존(HTTP/1.1, `Content-Length`, `ETag`)은 확인했다. **실제 omp gateway가 허브 계정으로 모델을 호출하는 것과 Access 정책 뒤에서의 동작은 확인하지 않았다.**
5. API 키 요청이 허브 IP 하나에서 나갈 때 공급자 한도에 영향이 없는지(한도는 조직·키 기준으로 추정).

결정 필요:

- ~~키링이 없는 Linux 서버에서 기기 키를 0600 파일로 저장하는 것을 허용할지~~ → 0.38.0에서 결정: 기기 키·서비스 토큰은 `hub-client.json`(0600)에 두고 로컬 API 키는 Linux에서 저장하지 않는다.
- 110 서버의 FileVault를 켤지(§5). 원격 서버라 켜면 재부팅 뒤 직접 잠금을 풀어야 한다.
- `aam-hub`를 110 서버에 어떻게 설치하고 상주시킬지(앱 번들 포함 여부, LaunchAgent).

결정됨:

- 허브 위치는 110 서버다(2026-12-01).
- 기기와 허브 사이는 Cloudflare Tunnel + Access 서비스 토큰이다(2026-12-01, 같은 날의 Tailscale 결정을 바꿈). 기기에는 따로 깔 것이 없다. 본인만 쓰는 기기에만 붙인다.
- 맥북은 지금 로그인을 유지하고 허브 연결을 더한다. 같은 계정이 양쪽에 있으면 맥북 쪽을 쓴다(2026-12-01).
- 2·3단계를 1단계(Linux)보다 먼저 한다(2026-12-01).
- **원본 `claude` CLI가 허브 구독 계정으로 동작하게 하는 기능은 만들지 않는다**(2026-12-16 검토, 위 미검증 1·2는 이 결정으로 닫는다).
  - 방식 (a) 기기 로컬 relay(`ANTHROPIC_BASE_URL` + 더미 인증)와 (b) 허브 access token 주입(`CLAUDE_CODE_OAUTH_TOKEN`) 모두 기기에서 사용자가 Anthropic의 로그인 흐름을 거치지 않았는데 구독 자격 증명으로 요청을 보내게 하는 일이다. [법적·규정 준수 안내](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use)는 제3자가 "route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users"하는 것과 "collect, store, or intermediate Claude.ai credentials or session tokens"를 허용하지 않고, "sign-in to a Claude account must complete through Anthropic's own flow"라고 한다. 허용하는 것은 "an end user from signing in to the unmodified Claude Code binary with their own Claude subscription"이다. 본인 계정·본인 기기여도 허브가 access token을 다른 기기의 `claude`에 내주는 것은 이 범위에 들지 않는다고 판단했고, 문서에 "본인 기기 간 공유" 예외는 없다.
  - (a)는 구독 로그인이 없는 `claude`가 구독 모드로 동작하려면 가짜 자격 증명(더미 `CLAUDE_CODE_OAUTH_TOKEN`)과 `ANTHROPIC_BASE_URL`이 필요하고, relay가 진짜 access token을 끼워 넣어야 한다. [LLM gateway 문서](https://code.claude.com/docs/en/llm-gateway#subscriptions-and-gateways)는 base URL만 바꾸는 경우를 "저장된 claude.ai 로그인이 그대로 활성 자격 증명"인 경우로 설명하고, 게이트웨이가 `Authorization`과 OAuth `anthropic-beta`를 전달해야 한다고 한다. 즉 문서가 다루는 것은 **그 기기 사용자가 직접 로그인한** 경우뿐이다. 또 `ANTHROPIC_BASE_URL`·`ANTHROPIC_AUTH_TOKEN`은 CLAUDE.md의 `AUTH_OVERRIDE_CONFLICT` 대상이라, Ojak이 넣은 것과 사용자가 넣은 것을 가르는 예외를 새로 만들어야 하고 그 예외가 곧 인증 대체 경로다.
  - (b)는 access token이 몇 시간이면 만료되고 `CLAUDE_CODE_OAUTH_TOKEN`은 [세션 중 갱신되지 않으며](https://code.claude.com/docs/en/authentication#generate-a-long-lived-token) refresh token은 허브 밖으로 나가지 않는다는 원칙과 맞지 않는다. 환경 변수로 넣으면 프로세스 환경(`ps eww`·자식 프로세스)에 비밀이 남는다. 1년짜리 `claude setup-token`은 사용자가 그 기기에서 직접 만들어 쓰는 도구이고, 허브가 대신 내주는 용도가 아니다.
  - 허용되는 대안은 두 가지뿐이다. 그 기기에서 `claude auth login`으로 사용자가 직접 로그인하거나(지금 방식), Console API 키를 쓰는 것이다. 후자는 [같은 문서](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use)가 "billed to the key owner"인 한 허용한다고 쓴 경로이고 `ANTHROPIC_BASE_URL`+gateway 인증은 문서화된 방식이다. 하지만 구독이 아니라 API 요금이고, 0.37.0의 API 키 중계(omp 전용)와 `claude -p` 비대화형 제한과 별도로 설계해야 해서 이 검토 범위가 아니다. 필요하면 새 설계 문서로 다룬다.
