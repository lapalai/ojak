//! omp 연결이 쓰는 loopback 포트 묶음. 포트는 기계 전체에서 하나뿐이라, 한 기계에서 OS 사용자 둘 이상이
//! omp 연결을 켜면 고정 포트가 부딪힌다. 그래서 사용자마다 묶음 하나를 정해 `AAM_HOME/ports.json`에 적어 둔다.
//!
//! - 파일이 없으면 기본 묶음(4020 / 4101~4199 / 8765)이다. 이전 설치와 사용자가 하나뿐인 기계는 그대로다.
//! - 처음 omp 연결을 켤 때 기본 묶음을 다른 사용자가 쓰고 있으면 빈 묶음을 골라 적는다. 한 번 적으면 바꾸지 않는다
//!   (omp 설정·확장·LaunchAgent가 이 값을 담고 있다).
//! - 허브(`aam-hub`, 4030·4031)는 대상이 아니다. 허브는 한 사용자에서만 돌린다.

use serde::{Deserialize, Serialize};
use std::{io, net::{Ipv4Addr, TcpListener}, path::{Path, PathBuf}};

/// 묶음 0의 값. `crate::BRIDGE_PORT`와 같다.
const BASE_BRIDGE: u16 = 4020;
const BASE_GATEWAY_FIRST: u16 = 4101;
const BASE_BROKER: u16 = 8765;
/// gateway 범위 크기(4101~4199).
const GATEWAY_SPAN: u16 = 99;
/// 묶음 사이 간격. 묶음 n은 기본값에 `n * STRIDE`를 더한다.
const STRIDE: u16 = 200;
/// 고를 수 있는 묶음 수(0 포함). 마지막 묶음의 broker 포트는 8765 + 1800 = 10565다.
const SETS: u16 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmpPorts {
    /// omp가 붙는 Ojak 브릿지 포트.
    pub bridge: u16,
    /// 계정별 omp gateway 범위(양 끝 포함).
    pub gateway_first: u16,
    pub gateway_last: u16,
    /// omp auth broker 포트.
    pub broker: u16,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    version: u32,
    #[serde(flatten)]
    ports: OmpPorts,
}

impl Default for OmpPorts {
    fn default() -> Self {
        Self::set(0)
    }
}

impl OmpPorts {
    fn set(index: u16) -> Self {
        let offset = index * STRIDE;
        Self {
            bridge: BASE_BRIDGE + offset,
            gateway_first: BASE_GATEWAY_FIRST + offset,
            gateway_last: BASE_GATEWAY_FIRST + offset + GATEWAY_SPAN - 1,
            broker: BASE_BROKER + offset,
        }
    }

    /// 범위가 뒤집혔거나 특권 포트를 가리키거나 서로 겹치는 값은 쓰지 않는다.
    fn valid(&self) -> bool {
        let gateways = self.gateway_first..=self.gateway_last;
        self.bridge >= 1024
            && self.broker >= 1024
            && self.gateway_first >= 1024
            && self.gateway_first <= self.gateway_last
            && self.bridge != self.broker
            && !gateways.contains(&self.bridge)
            && !gateways.contains(&self.broker)
    }

    pub fn bridge_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.bridge)
    }

    pub fn broker_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.broker)
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

pub fn path(home: &Path) -> PathBuf {
    home.join("ports.json")
}

/// 적어 둔 묶음. 파일이 없거나 읽을 수 없거나 값이 이상하면 기본 묶음이다.
/// 링크를 따라가지 않고 내 소유의 작은 파일만 읽는다(다른 사용자가 포트를 바꿔치기하지 못하게).
pub fn read(home: &Path) -> OmpPorts {
    stored(home).unwrap_or_default()
}

fn stored(home: &Path) -> Option<OmpPorts> {
    use std::io::Read;
    let mut file = crate::secure::open_read_no_follow(&path(home)).ok()?;
    if !crate::secure::file_owned_by_me(&file).ok()? || file.metadata().ok()?.len() > 4096 {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let stored: Stored = serde_json::from_slice(&bytes).ok()?;
    (stored.version == 1 && stored.ports.valid()).then_some(stored.ports)
}

/// omp 연결을 켤 때 부른다. 이미 적어 둔 묶음이 있으면 그것이다. 없으면 `mine`(이 사용자가 이미 기본 묶음을 쓰고 있는지)과
/// 포트 점유를 보고 묶음을 골라 적는다.
///
/// `mine`이 참이면 기본 묶음을 그대로 적는다: 이 사용자의 서비스·broker가 이미 그 포트에서 돌고 있으므로
/// "점유됨"을 다른 사용자로 오해해 옮기면 안 된다.
pub fn assign(home: &Path, mine: bool) -> io::Result<OmpPorts> {
    if let Some(ports) = stored(home) {
        return Ok(ports);
    }
    let ports = if mine { OmpPorts::default() } else { choose(&|port| port_bindable(port)).ok_or_else(|| io::Error::other("no free omp port set"))? };
    write(home, &ports)?;
    Ok(ports)
}

/// 브릿지와 broker 포트가 둘 다 비어 있는 첫 묶음. gateway 범위는 서비스가 뜰 때 빈 포트를 하나씩 고르므로 여기서 보지 않는다.
fn choose(free: &dyn Fn(u16) -> bool) -> Option<OmpPorts> {
    (0..SETS).map(OmpPorts::set).find(|ports| free(ports.bridge) && free(ports.broker))
}

/// 지금 이 포트를 열 수 있는지. 다른 사용자의 프로세스가 잡고 있으면 거짓이다.
fn port_bindable(port: u16) -> bool {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

fn write(home: &Path, ports: &OmpPorts) -> io::Result<()> {
    std::fs::create_dir_all(home)?;
    let target = path(home);
    if std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io::Error::other("ports.json is a link"));
    }
    let temporary = home.join(format!(".ports-{}.tmp", crate::new_id()));
    let bytes = serde_json::to_vec(&Stored { version: 1, ports: *ports }).map_err(io::Error::other)?;
    let result = std::fs::write(&temporary, bytes)
        .and_then(|()| crate::secure::restrict_file(&temporary))
        .and_then(|()| std::fs::rename(&temporary, &target));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aam-ports-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_default_set_is_the_ports_existing_installs_use() {
        let ports = OmpPorts::default();
        assert_eq!((ports.bridge, ports.gateway_first, ports.gateway_last, ports.broker), (4020, 4101, 4199, 8765));
        assert_eq!(ports.bridge, crate::BRIDGE_PORT);
        assert!(ports.is_default());
        assert_eq!(ports.bridge_url(), "http://127.0.0.1:4020");
        assert_eq!(ports.broker_url(), "http://127.0.0.1:8765");
    }

    #[test]
    fn port_sets_never_overlap_each_other() {
        let mut seen = std::collections::BTreeSet::new();
        for index in 0..SETS {
            let ports = OmpPorts::set(index);
            assert!(ports.valid(), "{ports:?}");
            for port in (ports.gateway_first..=ports.gateway_last).chain([ports.bridge, ports.broker]) {
                assert!(seen.insert(port), "port {port} is in two sets");
            }
        }
    }

    #[test]
    fn a_second_user_gets_the_next_set_when_another_user_holds_the_default_one() {
        // 다른 사용자가 기본 브릿지 포트만 잡고 있어도(broker는 아직 안 떴어도) 그 묶음을 통째로 건너뛴다.
        assert_eq!(choose(&|port| port != 4020), Some(OmpPorts::set(1)));
        assert_eq!(choose(&|port| port != 8765 && port != 4220), Some(OmpPorts::set(2)));
        assert_eq!(choose(&|_| true), Some(OmpPorts::default()));
        assert_eq!(choose(&|_| false), None);
    }

    #[test]
    fn a_missing_or_invalid_file_means_the_default_set_and_a_stored_set_is_never_replaced() {
        let home = temp();
        assert_eq!(read(&home), OmpPorts::default());
        std::fs::write(path(&home), br#"{"version":1,"bridge":80,"gatewayFirst":4101,"gatewayLast":4199,"broker":8765}"#).unwrap();
        assert_eq!(read(&home), OmpPorts::default(), "privileged port must be ignored");
        std::fs::write(path(&home), br#"{"version":1,"bridge":4150,"gatewayFirst":4101,"gatewayLast":4199,"broker":8765}"#).unwrap();
        assert_eq!(read(&home), OmpPorts::default(), "bridge inside the gateway range must be ignored");

        write(&home, &OmpPorts::set(3)).unwrap();
        assert_eq!(read(&home), OmpPorts::set(3));
        // 이미 정한 묶음은 `mine` 여부나 지금의 포트 점유와 상관없이 그대로다.
        assert_eq!(assign(&home, true).unwrap(), OmpPorts::set(3));
        assert_eq!(assign(&home, false).unwrap(), OmpPorts::set(3));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn an_existing_connection_keeps_the_default_set_even_though_its_own_ports_are_busy() {
        let home = temp();
        assert_eq!(assign(&home, true).unwrap(), OmpPorts::default());
        assert_eq!(read(&home), OmpPorts::default());
        assert!(path(&home).is_file());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
