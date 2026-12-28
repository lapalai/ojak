//! 무중단 버전 교대(Unix).
//!
//! launchd·systemd가 띄운 프로세스는 **관리자**다. 관리자는 요청을 읽지 않고 listening 소켓과 단일 실행 잠금만 쥔다. 실제 일은
//! 같은 실행 파일의 **작업자**가 한다. 교대할 때는 두 작업자가 잠깐 겹친다.
//!
//! 1. 관리자가 새 작업자를 띄운다. 새 작업자는 아무 요청도 받지 않고 준비만 한 뒤 `ready`를 보낸다.
//! 2. 예전 작업자가 새 연결 받기와 배경 작업을 멈추고(`drain`) 상태를 저장한 뒤 `drained`를 보낸다. 바빠서 못 멈추면 `busy`다.
//!    이 사이에 온 연결은 거절되지 않고 커널의 listen 대기열에 선다.
//! 3. 새 작업자가 권한을 받아(`activate`) 연결을 받기 시작하고 `active`를 보낸다.
//! 4. `PROBATION` 동안 새 작업자가 살아 있으면 예전 작업자는 `retire`를 받고, 하던 응답을 모두 마친 뒤 끝난다.
//!
//! 어느 단계든 실패하면 새 작업자를 끝내고 예전 작업자를 `resume`으로 되돌린다. 두 작업자가 동시에 연결을 받는 순간은 없다.
//! 교대가 끝나면 관리자도 같은 PID로 새 실행 파일을 `exec`한다.
//!
//! 관리자가 죽으면 작업자는 제어 연결이 닫힌 것을 보고 바로 끝난다(주인 없는 작업자가 포트를 쥐고 남지 않게).
use crate::ApiError;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const CONTROL_ENV: &str = "AAM_WORKER_CONTROL_FD";
const LISTENERS_ENV: &str = "AAM_WORKER_LISTENERS";
const STATE_ENV: &str = "AAM_SUPERVISOR_STATE";
const FRAME: usize = 64;
/// 새 작업자가 준비를 마칠 때까지. 저장소 열기와 허브 목록 읽기를 포함한다.
const READY_WAIT: Duration = Duration::from_secs(60);
/// 예전 작업자가 배경 작업을 마치고 멈출 때까지.
const DRAIN_WAIT: Duration = Duration::from_secs(45);
const ACTIVE_WAIT: Duration = Duration::from_secs(20);
/// 새 작업자가 이만큼 버틴 뒤에야 예전 작업자를 보낸다.
const PROBATION: Duration = Duration::from_secs(10);
/// 예전 작업자가 바빠서 거절하면 이 간격으로 이만큼 다시 시도한다.
const RETRY_EVERY: Duration = Duration::from_secs(3);
const RETRIES: u32 = 20;

fn failed(message: &str) -> ApiError {
    ApiError::new("SERVICE_HANDOFF_FAILED", message)
}

fn set_cloexec(fd: RawFd, on: bool) {
    // SAFETY: 이 프로세스가 가진 fd의 플래그만 바꾼다. async-signal-safe라 fork 뒤에도 부를 수 있다.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, if on { libc::FD_CLOEXEC } else { 0 });
    }
}

fn send(stream: &UnixStream, text: &str, fd: Option<RawFd>) -> io::Result<()> {
    let mut frame = [0u8; FRAME];
    let bytes = text.as_bytes();
    if bytes.len() >= FRAME {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    frame[..bytes.len()].copy_from_slice(bytes);
    let Some(fd) = fd else {
        return (&*stream).write_all(&frame);
    };
    // SAFETY: 모든 포인터는 이 함수의 지역 버퍼를 가리키고 sendmsg가 끝날 때까지 살아 있다. control 버퍼는 정렬된 u64 배열이다.
    let sent = unsafe {
        let mut iov = libc::iovec { iov_base: frame.as_mut_ptr().cast(), iov_len: FRAME };
        let mut control = [0u64; 8];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        libc::CMSG_DATA(header).cast::<RawFd>().write_unaligned(fd);
        libc::sendmsg(stream.as_raw_fd(), &message, 0)
    };
    match sent {
        n if n < 0 => Err(io::Error::last_os_error()),
        n if n as usize == FRAME => Ok(()),
        n => (&*stream).write_all(&frame[n as usize..]),
    }
}

/// 한 프레임을 읽는다. 상대가 닫았으면 `UnexpectedEof`다.
fn receive(stream: &UnixStream) -> io::Result<(String, Option<OwnedFd>)> {
    let mut frame = [0u8; FRAME];
    let mut passed = None;
    // SAFETY: `send`와 같다. 받은 fd는 곧바로 OwnedFd가 소유한다.
    let read = unsafe {
        let mut iov = libc::iovec { iov_base: frame.as_mut_ptr().cast(), iov_len: FRAME };
        let mut control = [0u64; 8];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of_val(&control) as _;
        let read = loop {
            let read = libc::recvmsg(stream.as_raw_fd(), &mut message, 0);
            if read >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break read;
            }
        };
        let header = libc::CMSG_FIRSTHDR(&message);
        if read > 0 && !header.is_null() && (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
            let fd = libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned();
            set_cloexec(fd, true);
            passed = Some(OwnedFd::from_raw_fd(fd));
        }
        read
    };
    match read {
        n if n < 0 => return Err(io::Error::last_os_error()),
        0 => return Err(io::ErrorKind::UnexpectedEof.into()),
        n => (&*stream).read_exact(&mut frame[n as usize..])?,
    }
    let end = frame.iter().position(|byte| *byte == 0).unwrap_or(FRAME);
    Ok((String::from_utf8_lossy(&frame[..end]).into_owned(), passed))
}

// ---- 관리자 ----

struct Worker {
    pid: libc::pid_t,
    control: UnixStream,
    since: Instant,
}
impl Worker {
    fn tell(&self, text: &str) {
        // 죽은 작업자에게 보내는 실패는 waitpid가 곧 알려 준다.
        let _ = send(&self.control, text, None);
    }
    fn kill(&self) {
        // SAFETY: 아직 waitpid로 거두지 않은 자기 자식의 PID다.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    /// 새 작업자의 `ready`를 기다린다.
    Preparing,
    /// 예전 작업자의 `drained`를 기다린다.
    Draining,
    /// 새 작업자의 `active`를 기다린다.
    Activating,
    /// 새 작업자가 일하고 예전 작업자는 되돌릴 때를 대비해 기다린다.
    Probation,
}

pub struct Supervisor {
    program: PathBuf,
    args: Vec<OsString>,
    worker_arg: String,
    listeners: BTreeMap<String, OwnedFd>,
    /// 수명 동안 쥐는 단일 실행 잠금.
    lock: Option<File>,
    current: Option<Worker>,
    /// 교대 중인 상대. `Preparing`~`Activating`에서는 새 작업자, `Probation`에서는 예전 작업자다.
    other: Option<(Worker, Stage, Instant)>,
    retiring: Vec<Worker>,
    wanted: bool,
    retries: u32,
    retry_at: Option<Instant>,
    respawn_at: Option<Instant>,
    backoff: Duration,
}

static HANGUP: AtomicBool = AtomicBool::new(false);
extern "C" fn on_hangup(_: libc::c_int) {
    HANGUP.store(true, Ordering::SeqCst);
}

/// 다음 실행 때도 같은 자리의 새 파일을 띄우도록, 링크를 풀지 않은 실행 경로를 쓴다.
fn program() -> Result<PathBuf, ApiError> {
    match std::env::args_os().next().map(PathBuf::from) {
        Some(path) if path.is_absolute() => Ok(path),
        _ => std::env::current_exe().map_err(|_| failed("실행 파일 위치를 확인하지 못했어요.")),
    }
}

impl Supervisor {
    /// `worker_arg`는 작업자로 띄울 때 원래 인자 뒤에 붙인다. `exec`로 이어받은 경우 `open`은 부르지 않는다.
    pub fn new(worker_arg: &str, open: impl FnOnce() -> Result<(Option<File>, BTreeMap<String, OwnedFd>), ApiError>) -> Result<Self, ApiError> {
        let mut supervisor = Self {
            program: program()?,
            args: std::env::args_os().skip(1).collect(),
            worker_arg: worker_arg.to_owned(),
            listeners: BTreeMap::new(),
            lock: None,
            current: None,
            other: None,
            retiring: Vec::new(),
            wanted: false,
            retries: 0,
            retry_at: None,
            respawn_at: None,
            backoff: Duration::from_secs(1),
        };
        let state = std::env::var(STATE_ENV).ok();
        std::env::remove_var(STATE_ENV);
        match state {
            Some(state) => supervisor.restore(&state)?,
            None => (supervisor.lock, supervisor.listeners) = open()?,
        }
        Ok(supervisor)
    }

    /// `lock=3;listen=rpc:5,public:6;workers=120:7,98:9` — 첫 작업자가 현재, 나머지는 퇴근 중이다.
    fn restore(&mut self, state: &str) -> Result<(), ApiError> {
        let bad = || failed("이어받을 상태를 읽지 못했어요.");
        // SAFETY: 직전 관리자(같은 PID)가 exec 직전에 cloexec를 끄고 적어 둔 자기 fd다. 여기서 한 번씩만 소유한다.
        let own = |fd: &str| -> Result<OwnedFd, ApiError> {
            let fd: RawFd = fd.parse().map_err(|_| bad())?;
            set_cloexec(fd, true);
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        };
        for part in state.split(';') {
            let (name, value) = part.split_once('=').ok_or_else(bad)?;
            for item in value.split(',').filter(|item| !item.is_empty()) {
                if name == "lock" {
                    self.lock = Some(File::from(own(item)?));
                    continue;
                }
                let (left, fd) = item.split_once(':').ok_or_else(bad)?;
                if name == "listen" {
                    self.listeners.insert(left.to_owned(), own(fd)?);
                    continue;
                }
                let worker = Worker { pid: left.parse().map_err(|_| bad())?, control: UnixStream::from(own(fd)?), since: Instant::now() };
                if self.current.is_none() { self.current = Some(worker) } else { self.retiring.push(worker) }
            }
        }
        self.current.as_ref().map(|_| ()).ok_or_else(bad)
    }

    fn spawn(&self) -> io::Result<Worker> {
        let (ours, theirs) = UnixStream::pair()?;
        ours.set_nonblocking(false)?;
        let mut fds: Vec<RawFd> = self.listeners.values().map(AsRawFd::as_raw_fd).collect();
        fds.push(theirs.as_raw_fd());
        let listeners = self.listeners.iter().map(|(name, fd)| format!("{name}:{}", fd.as_raw_fd())).collect::<Vec<_>>().join(",");
        let mut command = Command::new(&self.program);
        command.args(&self.args).arg(&self.worker_arg).env(CONTROL_ENV, theirs.as_raw_fd().to_string()).env(LISTENERS_ENV, listeners);
        // SAFETY: fork 뒤 자식에서 async-signal-safe한 fcntl만 부른다.
        unsafe {
            command.pre_exec(move || {
                fds.iter().for_each(|fd| set_cloexec(*fd, false));
                Ok(())
            });
        }
        let child = command.spawn()?;
        // Child를 버려도 프로세스는 남는다. 종료는 아래 waitpid(-1)가 거둔다.
        Ok(Worker { pid: child.id() as libc::pid_t, control: ours, since: Instant::now() })
    }

    /// 새 작업자를 버리고 예전 작업자를 되돌린다.
    fn abort(&mut self, reason: &str) {
        let Some((other, stage, _)) = self.other.take() else { return };
        eprintln!("handoff aborted stage={stage:?} reason={reason}");
        match stage {
            Stage::Probation => {
                // 새 작업자(current)가 죽었다. 예전 작업자가 다시 맡는다.
                other.tell("resume");
                self.current = Some(other);
            }
            _ => {
                other.kill();
                self.retiring.push(other);
                if stage != Stage::Preparing {
                    if let Some(current) = &self.current {
                        current.tell("resume");
                    }
                }
            }
        }
    }

    fn begin(&mut self) {
        self.wanted = false;
        self.retry_at = None;
        match self.spawn() {
            Ok(next) => self.other = Some((next, Stage::Preparing, Instant::now() + READY_WAIT)),
            Err(error) => eprintln!("handoff aborted stage=Spawn reason={error}"),
        }
    }

    /// 작업자 하나가 보낸 말. `from_other`면 교대 상대다.
    fn heard(&mut self, from_other: bool, text: &str, fd: Option<OwnedFd>) {
        let now = Instant::now();
        let stage = self.other.as_ref().map(|(_, stage, _)| *stage);
        match (text, from_other, stage) {
            // 첫 작업자는 겨룰 상대가 없으므로 준비되면 바로 맡는다.
            ("ready", false, _) => {
                if let Some(current) = &self.current { current.tell("activate") }
            }
            ("ready", true, Some(Stage::Preparing)) => {
                if let Some(current) = &self.current { current.tell("drain") }
                if let Some((_, stage, until)) = &mut self.other { (*stage, *until) = (Stage::Draining, now + DRAIN_WAIT) }
            }
            ("drained", false, Some(Stage::Draining)) => {
                if let Some((next, stage, until)) = &mut self.other {
                    next.tell("activate");
                    (*stage, *until) = (Stage::Activating, now + ACTIVE_WAIT);
                }
            }
            ("busy", false, Some(Stage::Draining)) => {
                // 예전 작업자는 스스로 이미 되돌아갔다.
                if let Some((next, ..)) = self.other.take() {
                    next.kill();
                    self.retiring.push(next);
                }
                self.retries += 1;
                if self.retries <= RETRIES { self.retry_at = Some(now + RETRY_EVERY) } else { eprintln!("handoff aborted stage=Draining reason=busy") }
            }
            ("active", true, Some(Stage::Activating)) => {
                if let (Some((next, ..)), Some(previous)) = (self.other.take(), self.current.take()) {
                    eprintln!("handoff active pid={} previous={}", next.pid, previous.pid);
                    self.current = Some(next);
                    self.other = Some((previous, Stage::Probation, now + PROBATION));
                }
            }
            ("handoff", false, _) => (self.wanted, self.retries) = (true, 0),
            (text, _, _) => {
                if let (Some(name), Some(fd)) = (text.strip_prefix("listen "), fd) {
                    self.listeners.insert(name.to_owned(), fd);
                }
            }
        }
    }

    fn reap(&mut self) {
        loop {
            let mut status = 0;
            // SAFETY: 자기 자식만 거둔다.
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                return;
            }
            if let Some(at) = self.retiring.iter().position(|worker| worker.pid == pid) {
                self.retiring.remove(at);
            } else if self.other.as_ref().is_some_and(|(worker, ..)| worker.pid == pid) {
                match self.other.as_ref().map(|(_, stage, _)| *stage) {
                    // 되돌릴 상대가 먼저 끝났다. 새 작업자는 그대로 일한다.
                    Some(Stage::Probation) => self.other = None,
                    _ => self.abort("new worker exited"),
                }
            } else if self.current.as_ref().is_some_and(|worker| worker.pid == pid) {
                let lived = self.current.take().map_or(Duration::ZERO, |worker| worker.since.elapsed());
                eprintln!("worker exited pid={pid} status={status}");
                match self.other.as_ref().map(|(_, stage, _)| *stage) {
                    Some(Stage::Probation) => self.abort("new worker exited"),
                    // 맡길 예전 작업자가 없다. 준비하던 작업자가 있으면 버리고 새로 띄운다.
                    _ => {
                        if let Some((next, ..)) = self.other.take() {
                            next.kill();
                            self.retiring.push(next);
                        }
                        self.backoff = if lived > Duration::from_secs(60) { Duration::from_secs(1) } else { (self.backoff * 2).min(Duration::from_secs(10)) };
                        self.respawn_at = Some(Instant::now() + self.backoff);
                    }
                }
            }
        }
    }

    fn exec_self(&mut self) {
        let Some(current) = &self.current else { return };
        let workers = std::iter::once(current).chain(&self.retiring);
        let mut fds: Vec<RawFd> = self.listeners.values().map(AsRawFd::as_raw_fd).collect();
        fds.extend(workers.clone().map(|worker| worker.control.as_raw_fd()));
        fds.extend(self.lock.as_ref().map(AsRawFd::as_raw_fd));
        let state = format!(
            "lock={};listen={};workers={}",
            self.lock.as_ref().map_or(String::new(), |lock| lock.as_raw_fd().to_string()),
            self.listeners.iter().map(|(name, fd)| format!("{name}:{}", fd.as_raw_fd())).collect::<Vec<_>>().join(","),
            workers.map(|worker| format!("{}:{}", worker.pid, worker.control.as_raw_fd())).collect::<Vec<_>>().join(","),
        );
        fds.iter().for_each(|fd| set_cloexec(*fd, false));
        // exec하면 처리기가 풀려 그 틈의 SIGHUP이 프로세스를 끝낸다. 무시 상태는 exec를 넘어 이어진다.
        // SAFETY: 신호 처리 방식만 바꾼다.
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
        // 성공하면 돌아오지 않는다. 방금 같은 파일의 작업자가 정상으로 일하고 있으므로 이 파일은 실행된다.
        let error = Command::new(&self.program).args(&self.args).env(STATE_ENV, state).exec();
        fds.iter().for_each(|fd| set_cloexec(*fd, true));
        // SAFETY: `run`에서 건 처리기를 되돌린다.
        unsafe {
            libc::signal(libc::SIGHUP, on_hangup as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
        eprintln!("supervisor exec failed: {error}");
    }

    /// 돌아오지 않는다. 종료 신호(SIGTERM)는 기본 동작대로 이 프로세스를 끝내고, 작업자는 제어 연결이 닫혀 따라 끝난다.
    pub fn run(mut self) -> ! {
        // SAFETY: 처리기는 원자값 하나만 바꾼다.
        unsafe {
            libc::signal(libc::SIGHUP, on_hangup as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
        if self.current.is_none() {
            self.respawn_at = Some(Instant::now());
        }
        loop {
            self.reap();
            let now = Instant::now();
            if HANGUP.swap(false, Ordering::SeqCst) {
                (self.wanted, self.retries) = (true, 0);
            }
            if self.current.is_none() && self.other.is_none() && self.respawn_at.is_none_or(|at| at <= now) {
                match self.spawn() {
                    Ok(worker) => (self.current, self.respawn_at) = (Some(worker), None),
                    Err(error) => {
                        eprintln!("worker start failed: {error}");
                        self.respawn_at = Some(now + Duration::from_secs(5));
                    }
                }
            }
            if self.current.is_some() && self.other.is_none() && (self.wanted || self.retry_at.is_some_and(|at| at <= now)) {
                self.begin();
            }
            if self.other.as_ref().is_some_and(|(_, _, until)| *until <= now) {
                if self.other.as_ref().is_some_and(|(_, stage, _)| *stage == Stage::Probation) {
                    if let Some((previous, ..)) = self.other.take() {
                        previous.tell("retire");
                        self.retiring.push(previous);
                    }
                    self.exec_self();
                } else {
                    self.abort("timeout");
                }
            }
            let mut polled: Vec<(bool, RawFd)> = Vec::new();
            polled.extend(self.current.as_ref().map(|worker| (false, worker.control.as_raw_fd())));
            polled.extend(self.other.as_ref().map(|(worker, ..)| (true, worker.control.as_raw_fd())));
            let mut fds: Vec<libc::pollfd> = polled.iter().map(|(_, fd)| libc::pollfd { fd: *fd, events: libc::POLLIN, revents: 0 }).collect();
            // SAFETY: `fds`는 호출 동안 살아 있는 지역 배열이다.
            unsafe {
                libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 100);
            }
            for ((from_other, fd), ready) in polled.into_iter().zip(fds) {
                if ready.revents & libc::POLLIN == 0 {
                    // 닫힌 연결(POLLHUP)은 곧 waitpid가 알려 준다. 그 사이 쉬지 않고 돌지 않게 한다.
                    if ready.revents != 0 { std::thread::sleep(Duration::from_millis(20)) }
                    continue;
                }
                // 앞선 말이 자리를 바꿨을 수 있으므로 fd로 다시 찾는다.
                let holder = if from_other { self.other.as_ref().map(|(worker, ..)| worker) } else { self.current.as_ref() };
                let Some(worker) = holder.filter(|worker| worker.control.as_raw_fd() == fd) else { continue };
                match receive(&worker.control) {
                    Ok((text, passed)) => self.heard(from_other, &text, passed),
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        }
    }
}

// ---- 작업자 ----

/// 교대 때 작업자가 하는 일.
pub trait Generation: Send + Sync {
    /// 새 연결 받기와 배경 작업을 멈추고 상태를 저장한다. 지금 멈출 수 없으면 되돌린 뒤 거짓을 돌려준다.
    fn drain(&self) -> bool;
    /// 멈춘 것을 모두 되돌린다.
    fn resume(&self);
    /// 이미 받은 요청을 모두 마쳤는지.
    fn idle(&self) -> bool;
}

/// 작업자가 쥔 관리자와의 연결.
pub struct Link {
    control: UnixStream,
    listeners: Mutex<BTreeMap<String, OwnedFd>>,
}

impl Link {
    /// 관리자가 띄운 작업자면 연결을 돌려준다. 환경 변수는 지워 자식에게 넘기지 않는다. 스레드를 만들기 전에 부른다.
    pub fn from_env() -> Result<Option<Arc<Self>>, ApiError> {
        let control = std::env::var(CONTROL_ENV).ok();
        let listeners = std::env::var(LISTENERS_ENV).unwrap_or_default();
        std::env::remove_var(CONTROL_ENV);
        std::env::remove_var(LISTENERS_ENV);
        let Some(control) = control else { return Ok(None) };
        let own = |fd: &str| -> Result<OwnedFd, ApiError> {
            let fd: RawFd = fd.parse().map_err(|_| failed("관리자와의 연결을 확인하지 못했어요."))?;
            set_cloexec(fd, true);
            // SAFETY: 관리자가 이 프로세스에 물려준 fd이고 환경 변수를 지웠으므로 한 번만 소유한다.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        };
        let mut found = BTreeMap::new();
        for item in listeners.split(',').filter(|item| !item.is_empty()) {
            let (name, fd) = item.split_once(':').ok_or_else(|| failed("물려받은 연결 자리를 읽지 못했어요."))?;
            found.insert(name.to_owned(), own(fd)?);
        }
        Ok(Some(Arc::new(Self { control: UnixStream::from(own(&control)?), listeners: Mutex::new(found) })))
    }

    /// 물려받은 listening 소켓. 이름마다 한 번만 꺼낸다.
    pub fn take(&self, name: &str) -> Option<OwnedFd> {
        self.listeners.lock().unwrap_or_else(|e| e.into_inner()).remove(name)
    }

    /// 새로 연 listening 소켓을 관리자에게도 맡긴다. 다음 작업자가 물려받는다.
    pub fn share(&self, name: &str, listener: &impl AsRawFd) {
        let _ = send(&self.control, &format!("listen {name}"), Some(listener.as_raw_fd()));
    }

    /// 준비를 알리고 권한을 받을 때까지 기다린다.
    pub fn wait_activation(&self) -> Result<(), ApiError> {
        send(&self.control, "ready", None).map_err(|_| failed("관리자와의 연결이 끊겼어요."))?;
        loop {
            match receive(&self.control) {
                Ok((text, _)) if text == "activate" => return Ok(()),
                Ok(_) => {}
                Err(_) => return Err(failed("관리자와의 연결이 끊겼어요.")),
            }
        }
    }

    /// 연결을 받기 시작했다고 알린다.
    pub fn active(&self) {
        let _ = send(&self.control, "active", None);
    }

    /// 지금 자리에 있는 실행 파일로 교대해 달라고 한다.
    pub fn request_handoff(&self) -> Result<(), ApiError> {
        send(&self.control, "handoff", None).map_err(|_| failed("관리자와의 연결이 끊겼어요."))
    }

    /// 관리자의 말을 듣는 스레드를 띄운다. 관리자가 사라지면 이 프로세스도 끝난다.
    pub fn follow(self: &Arc<Self>, generation: Arc<dyn Generation>) {
        let link = Arc::clone(self);
        std::thread::spawn(move || loop {
            match receive(&link.control) {
                Ok((text, _)) => match text.as_str() {
                    "drain" => {
                        let answer = if generation.drain() { "drained" } else { "busy" };
                        let _ = send(&link.control, answer, None);
                    }
                    "resume" => generation.resume(),
                    "retire" => {
                        while !generation.idle() {
                            std::thread::sleep(Duration::from_millis(200));
                        }
                        std::process::exit(0);
                    }
                    _ => {}
                },
                Err(_) => std::process::exit(1),
            }
        });
    }
}

// ---- 연결 받기 ----

/// 멈췄다 다시 시작할 수 있는 연결 받기 루프의 스위치. `stop`은 모든 루프가 accept에서 완전히 빠져나온 뒤에 돌아온다.
#[derive(Default)]
pub struct Gate {
    closed: AtomicBool,
    accepting: AtomicUsize,
}
impl Gate {
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        while self.accepting.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    pub fn open(&self) {
        self.closed.store(false, Ordering::SeqCst);
    }

    /// 다음 연결을 기다린다. 닫혀 있는 동안에는 listening 소켓을 건드리지 않아 연결이 다음 작업자의 몫으로 남는다.
    /// `listener`는 non-blocking이어야 한다.
    fn next<T>(&self, fd: RawFd, accept: impl Fn() -> io::Result<T>) -> io::Result<T> {
        loop {
            self.accepting.fetch_add(1, Ordering::SeqCst);
            if self.closed.load(Ordering::SeqCst) {
                self.accepting.fetch_sub(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: 지역 변수 하나를 가리킨다.
            unsafe {
                libc::poll(&mut ready, 1, 50);
            }
            let accepted = if ready.revents == 0 || self.closed.load(Ordering::SeqCst) { None } else { Some(accept()) };
            self.accepting.fetch_sub(1, Ordering::SeqCst);
            match accepted {
                None => {}
                Some(Err(error)) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {}
                Some(result) => return result,
            }
        }
    }

    pub fn accept_tcp(&self, listener: &TcpListener) -> io::Result<TcpStream> {
        let (stream, _) = self.next(listener.as_raw_fd(), || listener.accept())?;
        // macOS는 받은 소켓이 listener의 non-blocking을 물려받는다.
        stream.set_nonblocking(false)?;
        Ok(stream)
    }

    pub fn accept_local(&self, listener: &crate::LocalListener) -> io::Result<crate::LocalStream> {
        let stream = self.next(listener.as_raw_fd(), || listener.accept())?;
        stream.set_nonblocking(false)?;
        Ok(stream)
    }
}

/// 물려받은 TCP listening 소켓, 없으면 새로 열어 관리자에게도 맡긴 소켓. 관리자가 없으면 그냥 연다.
pub fn tcp_listener(link: Option<&Link>, name: &str, port: u16) -> io::Result<TcpListener> {
    let listener = match link.and_then(|link| link.take(name)) {
        Some(fd) => TcpListener::from(fd),
        None => {
            let listener = TcpListener::bind(("127.0.0.1", port))?;
            if let Some(link) = link {
                link.share(name, &listener);
            }
            listener
        }
    };
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// 관리자가 처음 여는 소켓을 넘길 때 쓴다.
pub fn into_fd(listener: impl IntoRawFd) -> OwnedFd {
    // SAFETY: 방금 소유권을 넘겨받은 fd다.
    unsafe { OwnedFd::from_raw_fd(listener.into_raw_fd()) }
}
