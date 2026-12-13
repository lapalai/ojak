use crate::{ApiError, ProcessIdentity};

#[cfg(target_os = "macos")]
#[repr(C)]
struct BsdInfo {
    flags: u32,
    status: u32,
    xstatus: u32,
    pid: u32,
    ppid: u32,
    uid: u32,
    gid: u32,
    ruid: u32,
    rgid: u32,
    svuid: u32,
    svgid: u32,
    reserved: u32,
    comm: [u8; 16],
    name: [u8; 32],
    nfiles: u32,
    pgid: u32,
    jobc: u32,
    tdev: u32,
    tpgid: u32,
    nice: i32,
    start_sec: u64,
    start_usec: u64,
}
#[cfg(target_os = "macos")]
extern "C" {
    fn proc_pidinfo(
        pid: libc::c_int,
        flavor: libc::c_int,
        arg: u64,
        buffer: *mut libc::c_void,
        size: libc::c_int,
    ) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn boot_id() -> Result<String, ApiError> {
    static BOOT: std::sync::LazyLock<Result<String, ApiError>> = std::sync::LazyLock::new(|| {
        let name = b"kern.bootsessionuuid\0";
        let mut buffer = [0u8; 128];
        let mut len = buffer.len();
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr().cast(),
                buffer.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len == 0 || len > buffer.len() {
            return Err(ApiError::new(
                "PROCESS_INSPECTION_FAILED",
                "부팅 세션을 확인하지 못했습니다",
            ));
        }
        Ok(String::from_utf8_lossy(&buffer[..len])
            .trim_end_matches('\0')
            .to_owned())
    });
    BOOT.clone()
}

/// PID 재사용을 프로세스 종료와 구별하기 위해 birth time과 boot identity를 함께 확인합니다.
#[cfg(target_os = "macos")]
pub fn process_identity(pid: u32) -> Result<ProcessIdentity, ApiError> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(ApiError::new(
            "PROCESS_NOT_FOUND",
            "유효하지 않은 프로세스 ID입니다",
        ));
    }
    let mut info = std::mem::MaybeUninit::<BsdInfo>::zeroed();
    let n = unsafe {
        proc_pidinfo(
            pid as i32,
            3,
            0,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<BsdInfo>() as i32,
        )
    };
    if n as usize != std::mem::size_of::<BsdInfo>() {
        let err = std::io::Error::last_os_error();
        let code = if matches!(err.raw_os_error(), Some(libc::ESRCH) | Some(libc::ENOENT)) {
            "PROCESS_NOT_FOUND"
        } else {
            "PROCESS_INSPECTION_FAILED"
        };
        return Err(ApiError::new(
            code,
            "프로세스 시작 시각을 확인하지 못했습니다",
        ));
    }
    let info = unsafe { info.assume_init() };
    if info.pid != pid || info.start_sec == 0 {
        return Err(ApiError::new(
            "PROCESS_INSPECTION_FAILED",
            "프로세스 식별 정보가 일치하지 않습니다",
        ));
    }
    Ok(ProcessIdentity {
        pid,
        started_at: format!("{}:{:06}", info.start_sec, info.start_usec),
        boot_id: boot_id()?,
    })
}
#[cfg(windows)]
pub fn process_identity(pid: u32) -> Result<ProcessIdentity, ApiError> {
    // 생성 시각은 GetProcessTimes의 FILETIME(1601-01-01 이후 100ns)이다.
    // BootId는 레지스트리에서 읽어 저장만 한다. 재부팅 전후 검증 전이므로
    // all_from_previous_boot와 부팅 비교 반환은 이 값을 근거로 쓰지 않는다.
    let started = crate::winutil::creation_filetime(pid)?;
    Ok(ProcessIdentity {
        pid,
        started_at: started.to_string(),
        boot_id: crate::winutil::boot_id_candidate(),
    })
}
#[cfg(target_os = "linux")]
pub fn process_identity(pid: u32) -> Result<ProcessIdentity, ApiError> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(ApiError::new(
            "PROCESS_NOT_FOUND",
            "유효하지 않은 프로세스 ID입니다",
        ));
    }
    let stat = linux::read_stat(pid)?;
    Ok(ProcessIdentity {
        pid,
        started_at: stat.start_ticks.to_string(),
        boot_id: linux::boot_id()?,
    })
}
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn process_identity(_pid: u32) -> Result<ProcessIdentity, ApiError> {
    Err(ApiError::new(
        "UNSUPPORTED_PLATFORM",
        "현재 프로세스 검증은 macOS·Windows·Linux에서만 지원합니다",
    ))
}

/// Linux `/proc` 기반 프로세스 조회. libproc(macOS)·Toolhelp(Windows)의 대응이다.
/// 식별은 `/proc/<pid>/stat`의 starttime(부팅 뒤 clock tick)과 `/proc/sys/kernel/random/boot_id`다.
/// 좀비(Z)·종료 중(X)은 이미 끝난 프로세스로 보고 `PROCESS_NOT_FOUND`를 돌려준다.
#[cfg(target_os = "linux")]
pub mod linux {
    use crate::ApiError;
    use std::fs;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Stat {
        pub parent: u32,
        pub group: u32,
        /// 제어 터미널의 장치 번호. 0이면 없다.
        pub tty: u32,
        pub start_ticks: u64,
    }

    /// `/proc/<pid>/stat` 한 줄을 해석한다. comm에는 공백·괄호가 들어갈 수 있어 마지막 `)` 뒤부터 읽는다.
    /// 반환값이 `None`이면 좀비·종료 중이거나 형식이 맞지 않는 줄이다.
    pub fn parse_stat(text: &str) -> Option<Stat> {
        let rest = &text[text.rfind(')')? + 1..];
        let mut fields = rest.split_ascii_whitespace();
        let state = fields.next()?;
        if matches!(state, "Z" | "X" | "x") {
            return None;
        }
        let parent = fields.next()?.parse().ok()?;
        let group = fields.next()?.parse().ok()?;
        // 6 session, 7 tty_nr, 8 tpgid, 9 flags, 10~13 faults, 14~17 times, 18 priority, 19 nice, 20 threads, 21 itrealvalue, 22 starttime
        let _session = fields.next()?;
        let tty = fields.next()?.parse::<i64>().ok()?.max(0) as u32;
        let start_ticks = fields.nth(14)?.parse().ok()?;
        Some(Stat { parent, group, tty, start_ticks })
    }

    pub fn read_stat(pid: u32) -> Result<Stat, ApiError> {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(text) => parse_stat(&text).ok_or_else(|| {
                ApiError::new("PROCESS_NOT_FOUND", "프로세스가 종료되었거나 식별 정보가 변경되었습니다")
            }),
            Err(error) if matches!(error.raw_os_error(), Some(libc::ESRCH) | Some(libc::ENOENT)) => Err(
                ApiError::new("PROCESS_NOT_FOUND", "프로세스가 종료되었습니다"),
            ),
            Err(_) => Err(ApiError::new(
                "PROCESS_INSPECTION_FAILED",
                "프로세스 시작 시각을 확인하지 못했습니다",
            )),
        }
    }

    pub fn boot_id() -> Result<String, ApiError> {
        static BOOT: std::sync::LazyLock<Result<String, ApiError>> = std::sync::LazyLock::new(|| {
            let id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .map(|text| text.trim().to_owned())
                .unwrap_or_default();
            if id.is_empty() {
                Err(ApiError::new("PROCESS_INSPECTION_FAILED", "부팅 세션을 확인하지 못했습니다"))
            } else {
                Ok(id)
            }
        });
        BOOT.clone()
    }

    fn pids() -> std::io::Result<Vec<u32>> {
        Ok(fs::read_dir("/proc")?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .collect())
    }

    /// 살아 있는 프로세스의 부모 PID.
    pub fn parent_of(pid: u32) -> Result<u32, ApiError> {
        read_stat(pid).map(|stat| stat.parent)
    }

    /// 직계 자식 PID. 조회 중 사라진 프로세스는 건너뛴다. `/proc`을 읽지 못하면 오류다.
    pub fn children_of(parent: u32) -> Result<Vec<u32>, ApiError> {
        let failed = || ApiError::new("PROCESS_INSPECTION_FAILED", "프로세스 목록을 확인하지 못했습니다");
        Ok(pids()
            .map_err(|_| failed())?
            .into_iter()
            .filter(|pid| read_stat(*pid).is_ok_and(|stat| stat.parent == parent))
            .collect())
    }

    /// 프로세스 그룹 구성원 PID.
    pub fn group_members(group: u32) -> Result<Vec<u32>, ApiError> {
        let failed = || ApiError::new("PROCESS_INSPECTION_FAILED", "프로세스 목록을 확인하지 못했습니다");
        Ok(pids()
            .map_err(|_| failed())?
            .into_iter()
            .filter(|pid| read_stat(*pid).is_ok_and(|stat| stat.group == group))
            .collect())
    }

    /// 프로세스의 (실효, 실제) 사용자 ID. `/proc/<pid>/status`의 `Uid:` 줄이다.
    pub fn uids_of(pid: u32) -> Option<(u32, u32)> {
        let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let mut fields = text.lines().find_map(|line| line.strip_prefix("Uid:"))?.split_ascii_whitespace();
        let real = fields.next()?.parse().ok()?;
        let effective = fields.next()?.parse().ok()?;
        Some((effective, real))
    }

    /// 부팅 시각(Unix 초). `/proc/stat`의 `btime`이다.
    pub fn boot_time_secs() -> Option<i64> {
        fs::read_to_string("/proc/stat").ok()?.lines().find_map(|line| line.strip_prefix("btime "))?.trim().parse().ok()
    }

    /// 초당 clock tick 수(`starttime`의 단위).
    pub fn ticks_per_second() -> i64 {
        match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
            ticks if ticks > 0 => ticks as i64,
            _ => 100,
        }
    }

    /// `ProcessIdentity.started_at`(부팅 뒤 tick)을 Unix epoch 밀리초로 바꾼다. btime이 초 단위라 ±1초쯤 오차가 있다.
    pub fn start_time_ms(ticks: u64) -> Option<i64> {
        let ticks = i64::try_from(ticks).ok()?;
        boot_time_secs()?.checked_mul(1000)?.checked_add(ticks.checked_mul(1000)? / ticks_per_second())
    }

    /// 프로세스의 현재 작업 디렉터리(`/proc/<pid>/cwd`). 절대 경로일 때만 돌려준다.
    pub fn cwd_of(pid: u32) -> Option<String> {
        let path = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        path.is_absolute().then(|| path.to_str().map(str::to_owned)).flatten()
    }

    /// 프로세스가 쓰는 현재 실행 파일 경로(`/proc/<pid>/exe`). 삭제된 파일은 `None`이다.
    pub fn executable_of(pid: u32) -> Option<std::path::PathBuf> {
        let path = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        (path.is_absolute() && !path.to_string_lossy().ends_with(" (deleted)")).then_some(path)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stat_parser_survives_spaces_and_parentheses_in_the_command_name() {
            let line = "4242 (my (weird) cmd) S 100 200 300 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 987654 1 2 3";
            let stat = parse_stat(line).unwrap();
            assert_eq!((stat.parent, stat.group, stat.tty, stat.start_ticks), (100, 200, 0, 987654));
            assert!(parse_stat("1 (x) Z 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 1 2").is_none());
            assert!(parse_stat("garbage").is_none());
        }

        #[test]
        fn own_identity_is_stable_and_a_reused_pid_is_not_the_same_process() {
            let first = crate::process_identity(std::process::id()).unwrap();
            let second = crate::process_identity(std::process::id()).unwrap();
            assert_eq!(first, second);
            let mut stale = first.clone();
            stale.started_at.push('0');
            assert!(!crate::process_alive(&stale));
            assert_eq!(parent_of(std::process::id()).unwrap(), std::os::unix::process::parent_id());
        }
    }
}

/// false는 미확인 상태도 포함합니다. lease 해제 판단에는 process_identity의 오류 종류를 사용하세요.
pub fn process_alive(identity: &ProcessIdentity) -> bool {
    process_identity(identity.pid)
        .map(|actual| actual == *identity)
        .unwrap_or(false)
}
