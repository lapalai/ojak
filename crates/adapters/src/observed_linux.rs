//! Linux OMP 관측. `/proc`만 읽는다: 정확한 실행 파일(`exe`), 소유자, 시작 identity(`stat`의 starttime + boot_id),
//! 쓰기 모드로 연 디스크 파일(`fd`·`fdinfo`). argv·환경 변수·메모리는 보지 않는다.
use super::*;
use aam_protocol::{proc_linux, ApiError};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    time::{Duration, Instant},
};

const MAX_PIDS: usize = 32_768;
const SCAN_LIMIT: Duration = Duration::from_millis(750);

pub(super) fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

pub(super) fn record(pid: u32, boot: &str) -> Result<Record, ApiError> {
    let stat = proc_linux::read_stat(pid)?;
    let (uid, real_uid) = proc_linux::uids_of(pid).ok_or_else(|| {
        ApiError::new("PROCESS_NOT_FOUND", "프로세스가 종료되었거나 식별 정보가 변경되었습니다.")
    })?;
    Ok(Record {
        pid,
        parent_pid: stat.parent,
        uid,
        real_uid,
        identity: Some(ProcessIdentity { pid, started_at: stat.start_ticks.to_string(), boot_id: boot.into() }),
        executable: proc_linux::executable_of(pid),
        cwd: None,
        terminal: stat.tty != 0,
    })
}

/// 프로세스가 쓰기 모드로 연 `.jsonl` 파일(현재 사용자 소유 일반 파일만). 둘째 값이 참이면 목록이 불완전하다.
pub(super) fn writers(pid: u32) -> (Vec<crate::observed_metadata::WriterFile>, bool) {
    use crate::observed_metadata::{WriterFile, MAX_FILES};
    const MAX_FDS: usize = 4096;
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return (Vec::new(), true);
    };
    let mut partial = false;
    let mut files = BTreeMap::new();
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_FDS {
            partial = true;
            break;
        }
        let Ok(entry) = entry else {
            partial = true;
            continue;
        };
        let name = entry.file_name();
        let Some(fd) = name.to_str().filter(|name| name.bytes().all(|b| b.is_ascii_digit())) else { continue };
        let Ok(target) = fs::read_link(entry.path()) else {
            partial = true;
            continue;
        };
        if !target.is_absolute() || target.extension().is_none_or(|extension| extension != "jsonl") {
            continue;
        }
        // fdinfo의 flags는 8진수 O_* 값이다. 접근 모드(하위 2비트)가 O_RDONLY가 아니면 쓰기 모드다.
        let flags = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}"))
            .ok()
            .and_then(|text| text.lines().find_map(|line| line.strip_prefix("flags:")).and_then(|value| i32::from_str_radix(value.trim(), 8).ok()));
        let Some(flags) = flags else {
            partial = true;
            continue;
        };
        if flags & libc::O_ACCMODE == libc::O_RDONLY {
            continue;
        }
        // 링크를 따라가 같은 파일인지 장치·inode로 확인한다. 지워진 파일은 건너뛴다.
        let Ok(stat) = fs::metadata(entry.path()) else {
            partial = true;
            continue;
        };
        if !stat.file_type().is_file() || stat.file_type().is_symlink() || stat.uid() != unsafe { libc::geteuid() } {
            continue;
        }
        if files.len() >= MAX_FILES {
            partial = true;
            break;
        }
        files.insert(target.clone(), WriterFile { path: target, device: stat.dev(), inode: stat.ino() });
    }
    (files.into_values().collect(), partial)
}

pub(crate) fn open_jsonl_writers(pid: u32) -> Vec<PathBuf> {
    writers(pid).0.into_iter().map(|file| file.path).collect()
}

pub(super) fn scan(binary: &Path, orca_paths: &[PathBuf], paths: &Paths, accounts: &[Account]) -> ObservedScan {
    let mut result = ObservedScan::default();
    let deadline = Instant::now() + SCAN_LIMIT;
    let uid = uid();
    let Ok(own) = aam_protocol::process_identity(std::process::id()) else {
        result.incomplete();
        return result;
    };
    let Ok(listing) = fs::read_dir("/proc") else {
        result.incomplete();
        return result;
    };
    let mut partial = false;
    let mut records = BTreeMap::new();
    let mut count = 0usize;
    for entry in listing.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()).filter(|pid| *pid > 0) else {
            continue;
        };
        count += 1;
        if count > MAX_PIDS || Instant::now() >= deadline {
            partial = true;
            break;
        }
        // 다른 사용자의 프로세스는 디렉터리 소유자로 먼저 거른다. 행(`/proc/<pid>`)이 사라졌으면 건너뛴다.
        match fs::metadata(entry.path()) {
            Ok(meta) if meta.uid() == uid => {}
            _ => continue,
        }
        match record(pid, &own.boot_id) {
            Ok(mut item) if item.uid == uid && item.real_uid == uid => {
                partial |= item.executable.is_none();
                if item.executable.as_deref() == Some(binary) {
                    item.cwd = proc_linux::cwd_of(item.pid);
                    partial |= item.cwd.is_none();
                }
                records.insert(item.pid, item);
            }
            Err(error) if error.code != "PROCESS_NOT_FOUND" => partial = true,
            _ => {}
        }
    }
    let candidates: Vec<_> = records.values().filter(|item| item.executable.as_deref() == Some(binary)).map(|item| item.pid).collect();
    for pid in candidates {
        let mut parent = records[&pid].parent_pid;
        let mut seen = BTreeSet::from([pid]);
        for _ in 0..MAX_ANCESTORS {
            if parent <= 1 || !seen.insert(parent) {
                break;
            }
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = records.entry(parent) {
                // 상위가 다른 사용자(예: root sshd) 것이어도 `/proc/<pid>/stat`은 읽힌다. 실행 파일은 보이지 않을 수 있다.
                match record(parent, &own.boot_id) {
                    Ok(item) => {
                        entry.insert(item);
                    }
                    Err(_) => {
                        partial = true;
                        break;
                    }
                }
            }
            parent = records[&parent].parent_pid;
        }
    }
    result = project(&records, binary, orca_paths, uid, |item| {
        if Instant::now() >= deadline {
            partial = true;
            return false;
        }
        match record(item.pid, &own.boot_id) {
            Ok(fresh) => {
                fresh.identity == item.identity
                    && fresh.uid == item.uid
                    && fresh.real_uid == item.real_uid
                    && fresh.parent_pid == item.parent_pid
                    && fresh.executable == item.executable
            }
            Err(error) => {
                partial |= error.code != "PROCESS_NOT_FOUND";
                false
            }
        }
    });
    enrich(&mut result, &records, binary, paths, accounts);
    if partial {
        result.incomplete();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_is_recorded_with_a_stable_identity_and_only_writable_jsonl_files_are_listed() {
        let own = aam_protocol::process_identity(std::process::id()).unwrap();
        let item = record(std::process::id(), &own.boot_id).unwrap();
        assert_eq!(item.identity.as_ref(), Some(&own));
        assert_eq!((item.uid, item.real_uid), (uid(), uid()));
        assert!(item.executable.is_some());

        let dir = std::env::temp_dir().join(format!("aam-observed-linux-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let writable = dir.join("write.jsonl");
        let readonly = dir.join("read.jsonl");
        let other = dir.join("write.txt");
        fs::write(&readonly, b"{}\n").unwrap();
        let held_write = fs::OpenOptions::new().write(true).create(true).truncate(true).open(&writable).unwrap();
        let held_read = fs::File::open(&readonly).unwrap();
        let held_other = fs::File::create(&other).unwrap();
        let (files, partial) = writers(std::process::id());
        let paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
        assert!(paths.contains(&writable), "쓰기로 연 jsonl은 목록에 있어야 한다: {paths:?}");
        assert!(!paths.contains(&readonly) && !paths.contains(&other));
        let _ = partial;
        drop((held_write, held_read, held_other));
        fs::remove_dir_all(&dir).unwrap();
    }
}
