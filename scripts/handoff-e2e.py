#!/usr/bin/env python3
"""빌드한 Ojak.app을 격리된 launchd 서비스로 띄우고, 요청이 오가는 동안 앱 폴더를 통째로 바꿔 `aam service restart`로 교대한다.

    scripts/handoff-e2e.py <다음 버전의 실행 파일이 있는 폴더> [<그다음 버전 폴더> …]

폴더에는 더 높은 버전으로 빌드한 `aam`·`aam-service`가 있어야 한다(`scripts/bump-version.mjs`를 적용한 별도 worktree의 `target/release`).
임시 HOME·AAM_HOME·빈 포트·별도 label만 쓰므로 이 Mac에 설치된 Ojak은 건드리지 않는다. 앱은 다시 서명해 실제 업데이트처럼 서명이
달라진다. 끊긴 요청이 하나라도 있거나 새 버전이 돌지 않으면 종료 코드 1이다.
"""
import json, os, plistlib, re, shutil, socket, subprocess, sys, tempfile, threading, time

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
APP = REPO + "/target/release/bundle/macos/Ojak.app"
LABEL = "ai.aam.handoff-e2e"
DOMAIN = f"gui/{os.getuid()}"
root = os.path.realpath(tempfile.mkdtemp(prefix="oh", dir="/tmp"))


def make(name, binaries=None):
    subprocess.run(["cp", "-R", APP, f"{root}/{name}"], check=True)
    if binaries:
        for binary in ("aam", "aam-service"):
            shutil.copy(f"{binaries}/{binary}", f"{root}/{name}/Contents/MacOS/{binary}")
        subprocess.run(["codesign", "--force", "--deep", "-s", "-", f"{root}/{name}"], check=True, capture_output=True)


os.makedirs(root + "/u/.omp")
os.makedirs(root + "/a", 0o700)
base = next(p for p in range(23000, 60000, 41) if all(socket.socket().connect_ex(("127.0.0.1", p + i)) for i in range(12)))
json.dump({"version": 1, "bridge": base, "broker": base + 1, "gatewayFirst": base + 2, "gatewayLast": base + 11}, open(root + "/a/ports.json", "w"))
open(root + "/a/bridge.json", "w").write('{"enabled":true}')
for name in ("auth-broker.token", "auth-gateway.token"):
    open(f"{root}/u/.omp/{name}", "w").write("t")
source = open(REPO + "/crates/service/tests/handoff.rs").read()
open(root + "/omp", "w").write(re.search(r'FAKE_OMP: &str = r#"(.*?)"#;', source, re.S)[1])
os.chmod(root + "/omp", 0o755)
make("Ojak.app")
bin_dir = root + "/Ojak.app/Contents/MacOS/"
env = {"HOME": root + "/u", "AAM_HOME": root + "/a", "OMP_NATIVE_BIN": root + "/omp", "PATH": "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin", "TMPDIR": tempfile.gettempdir()}
plistlib.dump({"Label": LABEL, "ProgramArguments": [bin_dir + "aam-service"], "RunAtLoad": True, "KeepAlive": True, "ProcessType": "Standard", "EnvironmentVariables": env, "StandardErrorPath": root + "/log", "StandardOutPath": root + "/out"}, open(root + "/p.plist", "wb"))


def sh(*args):
    return subprocess.run(args, capture_output=True, text=True, env=env)


def job(field):
    found = re.search(rf"\t{field} = (\d+)", sh("launchctl", "print", f"{DOMAIN}/{LABEL}").stdout)
    return found and found[1]


def gateways():
    return sorted(sh("pgrep", "-f", root + "/omp auth-gateway").stdout.split())


def request(session):
    try:
        token = open(root + "/a/bridge.token").read()
        body = json.dumps({"modelId": "claude-test", "options": {"model": {"id": "claude-test", "provider": "anthropic"}, "sessionId": session}})
        client = socket.create_connection(("127.0.0.1", base), 5)
        client.settimeout(40)
        client.sendall(f"POST /v1/pi/stream HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n{body}".encode())
        reply = b""
        while chunk := client.recv(65536):
            reply += chunk
        return b'"type":"done"' in reply and b" 200 " in reply[:20], reply[:300]
    except Exception as error:
        return False, repr(error)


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
    pid, relays = job("pid"), gateways()
    done, counts, failures, longest = threading.Event(), {"short": 0, "long": 0}, [], [0.0]

    def load(kind, index):
        while not done.is_set():
            started = time.time()
            ok, reply = request(f"{kind}-{index}")
            if ok:
                counts[kind] += 1
            else:
                failures.append((time.strftime("%H:%M:%S"), kind, reply))
            if kind == "short":
                longest[0] = max(longest[0], time.time() - started)
                time.sleep(0.005)

    threads = [threading.Thread(target=load, args=("short", i)) for i in range(4)] + [threading.Thread(target=load, args=("long", i)) for i in range(10)]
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
        time.sleep(12)
    print(sh(bin_dir + "aam", "service", "status").stdout.strip())
    done.set()
    [thread.join() for thread in threads]
    same = pid == job("pid") and job("runs") == "1" and relays == gateways()
    print(f"성공 {counts} · 실패 {len(failures)} {failures[:3]} · 짧은 요청 최장 {longest[0]:.2f}초 · 관리자 PID와 계정 중계 유지 {same}")
    workers = len(sh("pgrep", "-P", pid).stdout.split())
    print(f"남은 작업자 {workers}\n" + open(root + "/log").read())
    passed = swapped and len(sys.argv) > 1 and not failures and same and workers == 1
finally:
    sh("launchctl", "bootout", f"{DOMAIN}/{LABEL}")
    time.sleep(1)
    broker.kill()
    broker.wait()
    left = sh("pgrep", "-f", root).stdout.split()
    print("종료 뒤 남은 프로세스", left)
    shutil.rmtree(root, ignore_errors=True)
sys.exit(0 if passed and not left else 1)
