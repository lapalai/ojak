#!/usr/bin/env bash
# Linux 배포 tarball 만들기와 glibc 게이트. release.yml과 ci.yml이 같은 스크립트를 쓴다.
#
#   scripts/linux-tarball.sh build <version> <outdir>
#       target/release/{aam,aam-service}를 ojak-<version>-linux-<arch>/ 아래에 담아
#       <outdir>/ojak-<version>-linux-<arch>.tar.gz를 만든다. arch는 uname -m(x86_64|aarch64).
#   scripts/linux-tarball.sh gate <tarball> <version>
#       ① 바이너리가 요구하는 최대 GLIBC_ 버전이 2.35 이하인지 확인하고
#       ② ubuntu:22.04·debian:12 컨테이너에서 tarball을 풀어 `aam --version`,
#          `aam-service --version`, `aam setup --check`를 실행한다. 하나라도 실패하면 종료 코드 1이다.
#
# 게이트는 `docker run --rm -i`에 tarball을 stdin으로 흘려 보내므로 볼륨을 만들지 않는다.
# 릴리스용 Linux 바이너리는 반드시 ubuntu-22.04(-arm) 러너에서 빌드한다(glibc 2.35 기준선).
set -euo pipefail

MAX_GLIBC=2.35
IMAGES=(ubuntu:22.04 debian:12)

arch_name() {
  case "$(uname -m)" in
    x86_64|amd64) echo x86_64 ;;
    aarch64|arm64) echo aarch64 ;;
    *) echo "Unsupported architecture: $(uname -m)" >&2; return 1 ;;
  esac
}

build() {
  local version=$1 outdir=$2 arch top stage
  printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || { echo "Version must be X.Y.Z: $version" >&2; return 2; }
  arch=$(arch_name)
  top="ojak-${version}-linux-${arch}"
  for bin in aam aam-service; do
    [ -x "target/release/$bin" ] || { echo "Missing target/release/$bin; run cargo build --release -p aam-launcher -p aam-service first." >&2; return 1; }
  done
  stage=$(mktemp -d)
  trap 'rm -rf "$stage"' RETURN
  mkdir -p "$stage/$top" "$outdir"
  install -m 0755 target/release/aam target/release/aam-service "$stage/$top/"
  # 같은 입력이면 같은 바이트가 나오게 한다.
  tar --sort=name --owner=0 --group=0 --numeric-owner --mtime='UTC 2020-01-01' -C "$stage" -cf - "$top" | gzip -9n > "$outdir/$top.tar.gz"
  echo "$outdir/$top.tar.gz"
}

max_glibc() {
  # 인자: 바이너리 경로들. 동적 심볼이 요구하는 GLIBC_x.y 중 가장 높은 값을 출력한다.
  local found
  found=$(objdump -T "$@" 2>/dev/null | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -uV | tail -n 1 || true)
  printf '%s\n' "$found"
}

gate() {
  local tarball=$1 version=$2 arch top work highest image
  [ -f "$tarball" ] || { echo "No such tarball: $tarball" >&2; return 1; }
  arch=$(arch_name)
  top="ojak-${version}-linux-${arch}"
  [ "$(basename "$tarball")" = "$top.tar.gz" ] || { echo "Unexpected tarball name $(basename "$tarball"); expected $top.tar.gz" >&2; return 1; }

  # 구성 확인: 최상위 디렉터리 하나, aam과 aam-service만.
  local listing expected
  listing=$(tar -tzf "$tarball" | sed 's#/$##' | sort)
  expected=$(printf '%s\n' "$top" "$top/aam" "$top/aam-service" | sort)
  [ "$listing" = "$expected" ] || { echo "Unexpected tarball contents:" >&2; echo "$listing" >&2; return 1; }

  work=$(mktemp -d)
  trap 'rm -rf "$work"' RETURN
  tar -xzf "$tarball" -C "$work"
  highest=$(max_glibc "$work/$top/aam" "$work/$top/aam-service")
  if [ -z "$highest" ]; then
    echo "Could not read GLIBC_ requirements (objdump -T found none). A glibc-linked binary must require at least one." >&2
    return 1
  fi
  echo "Max required GLIBC_${highest} (allowed: ${MAX_GLIBC})"
  if [ "$(printf '%s\n%s\n' "$highest" "$MAX_GLIBC" | sort -V | tail -n 1)" != "$MAX_GLIBC" ]; then
    echo "GLIBC_${highest} is newer than ${MAX_GLIBC}: build on ubuntu-22.04 / ubuntu-22.04-arm." >&2
    return 1
  fi

  for image in "${IMAGES[@]}"; do
    echo "== $image =="
    # HOME은 컨테이너 안 임시 디렉터리다. 서비스는 띄우지 않는다.
    docker run --rm -i --label lapal.ephemeral=1 --label lapal.owner=ojak -e EXPECTED_VERSION="$version" "$image" sh -ec '
      d=$(mktemp -d)
      tar xz -C "$d"
      bin=$(echo "$d"/ojak-*)
      export HOME="$d/home"
      mkdir -p "$HOME"
      aam_version=$("$bin/aam" --version)
      service_version=$("$bin/aam-service" --version)
      echo "$aam_version"
      echo "$service_version"
      case "$aam_version" in *"$EXPECTED_VERSION"*) ;; *) echo "aam reports a different version than $EXPECTED_VERSION" >&2; exit 1 ;; esac
      case "$service_version" in *"$EXPECTED_VERSION"*) ;; *) echo "aam-service reports a different version than $EXPECTED_VERSION" >&2; exit 1 ;; esac
      "$bin/aam" setup --check >"$d/check.json"
      # 서비스가 없어도 JSON을 내야 한다. 비밀이 없는 최상위 키만 확인한다.
      grep -q "\"ready\"" "$d/check.json"
      echo "setup --check ok"
    ' < "$tarball"
  done
  echo "Linux gate passed for $top"
}

case "${1:-}" in
  build) [ $# -eq 3 ] || { echo "usage: $0 build <version> <outdir>" >&2; exit 2; }; build "$2" "$3" ;;
  gate) [ $# -eq 3 ] || { echo "usage: $0 gate <tarball> <version>" >&2; exit 2; }; gate "$2" "$3" ;;
  *) echo "usage: $0 build <version> <outdir> | gate <tarball> <version>" >&2; exit 2 ;;
esac
