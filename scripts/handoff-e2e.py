#!/usr/bin/env python3
"""빌드한 Ojak.app을 격리된 launchd 서비스로 띄우고, 요청이 오가는 동안 앱 폴더를 통째로 바꿔 `aam service restart`로 교대한다.

    scripts/handoff-e2e.py <다음 버전의 실행 파일이 있는 폴더> [<그다음 버전 폴더> …]

`aam-service`와 `aam-hub`를 함께 띄우고, 등록된 기기처럼 허브에 인증해 API 키 요청을 보내는 동안 둘을 차례로 바꾼다. 모든 응답이 끝
이벤트까지 도착하는지, 금액이 요청마다 정확히 한 번 더해지는지, 계정 목록이 줄거나 gateway가 오류 답을 받는 순간이 없는지 본다.

폴더에는 더 높은 버전으로 빌드한 `aam`·`aam-service`·`aam-hub`가 있어야 한다(`scripts/bump-version.mjs`를 적용한 별도 worktree의 `target/release`).
임시 HOME·AAM_HOME·빈 포트·별도 label만 쓰므로 이 Mac에 설치된 Ojak은 건드리지 않는다. 앱은 다시 서명해 실제 업데이트처럼 서명이
달라진다. 끊긴 요청이 하나라도 있거나 새 버전이 돌지 않으면 종료 코드 1이다.
"""
import hashlib, json, os, plistlib, re, shutil, socket, sqlite3, subprocess, sys, tempfile, threading, time

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
APP = REPO + "/target/release/bundle/macos/Ojak.app"
LABEL, HUB_LABEL = "ai.aam.handoff-e2e", "ai.aam.handoff-e2e-hub"
DOMAIN = f"gui/{os.getuid()}"
root = os.path.realpath(tempfile.mkdtemp(prefix="oh", dir="/tmp"))


def make(name, binaries=None):
    subprocess.run(["cp", "-R", APP, f"{root}/{name}"], check=True)
    if binaries:
        for binary in ("aam", "aam-service", "aam-hub"):
            shutil.copy(f"{binaries}/{binary}", f"{root}/{name}/Contents/MacOS/{binary}")
        subprocess.run(["codesign", "--force", "--deep", "-s", "-", f"{root}/{name}"], check=True, capture_output=True)


os.makedirs(root + "/u/.omp")
os.makedirs(root + "/a", 0o700)
base = next(p for p in range(23000, 60000, 41) if all(socket.socket().connect_ex(("127.0.0.1", p + i)) for i in range(14)))
json.dump({"version": 1, "bridge": base, "broker": base + 1, "gatewayFirst": base + 2, "gatewayLast": base + 10}, open(root + "/a/ports.json", "w"))
open(root + "/a/bridge.json", "w").write('{"enabled":true}')
for name in ("auth-broker.token", "auth-gateway.token"):
    open(f"{root}/u/.omp/{name}", "w").write("t")
source = open(REPO + "/crates/service/tests/handoff.rs").read()
open(root + "/omp", "w").write(re.search(r'FAKE_OMP: &str = r#"(.*?)"#;', source, re.S)[1])
os.chmod(root + "/omp", 0o755)
make("Ojak.app")
bin_dir = root + "/Ojak.app/Contents/MacOS/"
env = {"HOME": root + "/u", "AAM_HOME": root + "/a", "OMP_NATIVE_BIN": root + "/omp", "PATH": "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin", "TMPDIR": tempfile.gettempdir()}
hub_port = base + 11
plistlib.dump({"Label": HUB_LABEL, "ProgramArguments": [bin_dir + "aam-hub", "serve", "--port", str(hub_port), "--claim-port", str(hub_port + 1), "--no-access-check"], "RunAtLoad": True, "KeepAlive": True, "EnvironmentVariables": env, "StandardErrorPath": root + "/hub.log"}, open(root + "/hub.plist", "wb"))
plistlib.dump({"Label": LABEL, "ProgramArguments": [bin_dir + "aam-service"], "RunAtLoad": True, "KeepAlive": True, "ProcessType": "Standard", "EnvironmentVariables": env, "StandardErrorPath": root + "/log", "StandardOutPath": root + "/out"}, open(root + "/p.plist", "wb"))


def sh(*args):
    return subprocess.run(args, capture_output=True, text=True, env=env)


def job(field, label=LABEL):
    found = re.search(rf"\t{field} = (\d+)", sh("launchctl", "print", f"{DOMAIN}/{label}").stdout)
    return found and found[1]


def gateways():
    return sorted(sh("pgrep", "-f", root + "/omp auth-gateway").stdout.split())


def http(port, method, path, token=None, body=""):
    client = socket.create_connection(("127.0.0.1", port), 5)
    client.settimeout(40)
    auth = f"Authorization: Bearer {token}\r\n" if token else ""
    client.sendall(f"{method} {path} HTTP/1.1\r\nHost: x\r\n{auth}X-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n{body}".encode())
    reply = b""
    while chunk := client.recv(65536):
        reply += chunk
    return reply


def request(session, relay=False):
    """이 기기의 브릿지로 보내거나(`relay=False`), 다른 기기처럼 허브의 API 키로 보낸다."""
    model = MODEL if relay else "claude-test"
    body = json.dumps({"modelId": model, "options": {"model": {"id": model, "provider": "anthropic"}, "sessionId": session}})
    try:
        reply = http(hub_port, "POST", f"/hub/v1/api/{API}/v1/pi/stream", device, body) if relay else http(base, "POST", "/v1/pi/stream", open(root + "/a/bridge.token").read(), body)
        return b'"type":"done"' in reply and b" 200 " in reply[:20], reply[:300]
    except Exception as error:
        return False, repr(error)


# 요금을 아는 모델. 대역 응답의 usage(입력 1000·출력 100)는 $0.004 + $0.002다.
MODEL, PRICE, API, KEY = "claude-opus-5-5", 0.006, "api-e2e", "sk-ant-api03-" + "e" * 40


def listing():
    reply = json.loads(http(hub_port, "GET", "/hub/v1/accounts", device).split(b"\r\n\r\n", 1)[1])
    return len(reply["accounts"]), len(reply["apiAccounts"])


def prepare_hub():
    """임시 키체인에 가짜 키를 넣고, API 키 계정·정책을 저장하고, 시험 기기를 등록한다."""
    keychain = root + "/u/Library/Keychains/e2e.keychain-db"
    os.makedirs(os.path.dirname(keychain))
    os.makedirs(root + "/u/Library/Preferences")
    for command in (["create-keychain", "-p", "x", keychain], ["list-keychains", "-d", "user", "-s", keychain], ["default-keychain", "-d", "user", "-s", keychain], ["set-keychain-settings", keychain],
                    ["add-generic-password", "-A", "-a", API, "-s", "ai.aam.api-key", "-w", KEY, keychain]):
        result = sh("/usr/bin/security", *command)
        assert result.returncode == 0, (command[0], result.stderr)
    # 공식 CLI 대역: 로그인 상태에 답하고, 토큰은 프로필의 인증 파일에 있다.
    os.makedirs(root + "/claude-profile", 0o700)
    status = {"loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty", "email": "s@example.test", "orgId": "o"}
    open(root + "/claude", "w").write(f"""#!/bin/sh
case "$*" in
  --version) echo "2.1.316 (Claude Code)";;
  "auth status"*) echo '{json.dumps(status)}';;
  *) exit 1;;
esac
""")
    os.chmod(root + "/claude", 0o755)
    credentials = root + "/claude-profile/.credentials.json"
    json.dump({"claudeAiOauth": {"accessToken": "e2e-token", "refreshToken": "e2e", "expiresAt": int(time.time() * 1000) + 86_400_000}}, open(credentials, "w"))
    os.chmod(credentials, 0o600)
    db = sqlite3.connect(root + "/a/state.sqlite3")
    now = int(time.time() * 1000)
    common = {"label": "e2e", "profilePath": None, "binaryPath": None, "email": None, "verification": "api-key", "canLaunch": True, "enabled": True, "maxConcurrency": 0, "lastCheckedAt": now, "authStatus": "authenticated", "buckets": []}
    rows = {API: {**common, "id": API, "tool": "api", "provider": "anthropic", "identityKey": "apikey:" + hashlib.sha256(KEY.encode()).hexdigest()[:12]},
            "sub-e2e": {**common, "id": "sub-e2e", "tool": "claude", "provider": "anthropic", "email": "s@example.test", "identityKey": "anthropic|email:s@example.test|workspace:o", "verification": "preflight-verified", "profilePath": root + "/claude-profile", "binaryPath": root + "/claude"}}
    for key, row in rows.items():
        db.execute("INSERT OR REPLACE INTO accounts(id,body) VALUES (?,?)", (key, json.dumps(row)))
    policy = json.loads(db.execute("SELECT body FROM metadata WHERE key='policy'").fetchone()[0])
    policy["useApiCreditAfterLimit"] = True
    db.execute("UPDATE metadata SET body=? WHERE key='policy'", (json.dumps(policy),))
    db.commit()
    db.close()
    subprocess.run([bin_dir + "aam-hub", "setup", "--url", f"http://127.0.0.1:{hub_port}", "--access-client-id", "e2e.access"], input="secret\n", text=True, env=env, check=True, capture_output=True)
    print(sh("launchctl", "bootstrap", DOMAIN, root + "/hub.plist").stderr, end="")
    while socket.socket().connect_ex(("127.0.0.1", hub_port)):
        time.sleep(0.05)
    code = json.loads(sh(bin_dir + "aam-hub", "pair", "--json").stdout)["invite"].split(",")[2]
    reply = http(hub_port, "POST", "/hub/v1/pair", body=json.dumps({"code": code, "name": "e2e"}))
    return json.loads(reply.split(b"\r\n\r\n", 1)[1])["token"]


def hub_worker():
    return json.loads(http(hub_port, "GET", "/hub/v1/healthz").split(b"\r\n\r\n", 1)[1])["worker"]


broker = subprocess.Popen([root + "/omp", "broker", str(base + 1)], env=env)
passed = False
try:
    while socket.socket().connect_ex(("127.0.0.1", base + 1)):
        time.sleep(0.05)
    print(sh("launchctl", "bootstrap", DOMAIN, root + "/p.plist").stderr, end="")
    for _ in range(300):
        if request("warm")[0]:
            break
        time.sleep(0.1)
    else:
        raise SystemExit("켜지지 않음: " + open(root + "/log").read())
    device = prepare_hub()
    for _ in range(900):
        if listing() == (1, 1) and request("warm", True)[0]:
            break
        time.sleep(0.1)
    else:
        raise SystemExit(f"허브 경로가 준비되지 않음: {listing()} {request('warm', True)} " + sh(bin_dir + "aam", "status").stdout[:1500])
    # 첫 계정 조회가 끝나 목록이 자리 잡을 때까지 기다린다.
    steady = 0
    for _ in range(600):
        steady = steady + 1 if listing() == (1, 1) else 0
        if steady >= 80:
            break
        time.sleep(0.1)
    else:
        raise SystemExit(f"계정 목록이 자리 잡지 않음: {listing()} " + sh(bin_dir + "aam", "status").stdout[:1500])
    open(root + "/poll-errors", "w").close()
    paid_before = sqlite3.connect(root + "/a/state.sqlite3").execute("SELECT used_usd,unmetered_requests FROM api_credit_usage").fetchone()
    pid, relays, hub_pid = job("pid"), gateways(), job("pid", HUB_LABEL)
    done, counts, failures, longest = threading.Event(), {"short": 0, "long": 0, "relay": 0, "relay-long": 0, "list": 0}, [], [0.0]

    def load(kind, index):
        while not done.is_set():
            started = time.time()
            if kind == "list":
                try:
                    reply = listing()
                    ok = reply == (1, 1)
                except Exception as error:
                    ok, reply = False, repr(error)
                time.sleep(0.02)
            else:
                ok, reply = request("long" if kind.endswith("long") else f"{kind}-{index}", kind.startswith("relay"))
            if ok:
                counts[kind] += 1
            else:
                failures.append((time.strftime("%H:%M:%S"), kind, reply))
            if kind == "relay":
                # 월 상한($200)에 닿지 않게 천천히 보낸다.
                time.sleep(0.05)
            if kind == "short":
                longest[0] = max(longest[0], time.time() - started)
                time.sleep(0.005)

    threads = [threading.Thread(target=load, args=("short", i)) for i in range(4)] + [threading.Thread(target=load, args=("long", i)) for i in range(6)] + [threading.Thread(target=load, args=("relay", i)) for i in range(3)] + [threading.Thread(target=load, args=("relay-long", i)) for i in range(6)] + [threading.Thread(target=load, args=("list", 0))]
    [thread.start() for thread in threads]
    swapped = True
    for step, binaries in enumerate(sys.argv[1:]):
        make("next.app", binaries)
        os.rename(root + "/Ojak.app", f"{root}/prev{step}.app")
        os.rename(root + "/next.app", root + "/Ojak.app")
        started = time.time()
        result = sh(bin_dir + "aam", "service", "restart")
        swapped &= result.returncode == 0
        print(f"{sh(bin_dir + 'aam', '--version').stdout.strip()} 종료 코드 {result.returncode} {time.time() - started:.1f}초 {(result.stdout + result.stderr).strip()[:120]}")
        # 서비스의 예전 작업자가 물러나기 전에 허브도 바꿔, 둘이 겹쳐 있는 순간을 지나게 한다.
        worker = hub_worker()
        sh("launchctl", "kill", "SIGHUP", f"{DOMAIN}/{HUB_LABEL}")
        started = time.time()
        while hub_worker() == worker and time.time() - started < 30:
            time.sleep(0.05)
        swapped &= hub_worker() != worker
        print(f"  허브 교대 {time.time() - started:.1f}초")
        time.sleep(12)
    print(sh(bin_dir + "aam", "service", "status").stdout.strip())
    done.set()
    [thread.join() for thread in threads]
    same = pid == job("pid") and job("runs") == "1" and relays == gateways() and hub_pid == job("pid", HUB_LABEL)
    db = sqlite3.connect(root + "/a/state.sqlite3")
    used, unmetered = db.execute("SELECT used_usd,unmetered_requests FROM api_credit_usage").fetchone()
    unsettled = db.execute("SELECT COUNT(*) FROM api_credit_requests WHERE settled_at IS NULL").fetchone()[0]
    charged, expected = used - paid_before[0], (counts["relay"] + counts["relay-long"]) * PRICE
    exact = abs(charged - expected) < 1e-6 and unmetered == paid_before[1] and unsettled == 0
    polls = open(root + "/poll-errors").read()
    print(f"허브 API 요청 금액 ${charged:.3f} (기대 ${expected:.3f}) · 미확인 {unmetered - paid_before[1]} · 미확정 {unsettled} · gateway가 받은 오류 {polls.count(chr(10))}건 {polls[:300]}")
    print(f"성공 {counts} · 실패 {len(failures)} {failures[:3]} · 짧은 요청 최장 {longest[0]:.2f}초 · 관리자 PID와 계정 중계 유지 {same}")
    workers = len(sh("pgrep", "-P", pid).stdout.split())
    print(f"남은 작업자 {workers}\n" + open(root + "/log").read())
    passed = swapped and len(sys.argv) > 1 and not failures and same and workers == 1 and exact and not polls
finally:
    sh("launchctl", "bootout", f"{DOMAIN}/{HUB_LABEL}")
    sh("launchctl", "bootout", f"{DOMAIN}/{LABEL}")
    time.sleep(1)
    broker.kill()
    broker.wait()
    left = sh("pgrep", "-f", root).stdout.split()
    print("종료 뒤 남은 프로세스", left)
    shutil.rmtree(root, ignore_errors=True)
sys.exit(0 if passed and not left else 1)
