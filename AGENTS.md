# dropbox-sync-agent 에이전트 지침

상위 전역 지침을 함께 따른다. 이 저장소는 개인용 공개 저장소이며, 파일을 수정하면 자기 변경만 커밋하고 즉시 `origin`에 push한다. 원격이 앞서 있으면 `git pull --rebase` 후 push하며 force push하지 않는다.

## 시작 전 읽을 문서

- 구조나 데이터 흐름을 바꾸기 전 `docs/architecture.md`와 `docs/sync-semantics.md`를 읽는다.
- cursor·삭제·충돌·초기화를 바꾸기 전 `docs/conflict-and-recovery.md`를 읽는다.
- 설치·실행본을 바꾸기 전 `docs/client-setup.md`와 해당 OS runbook을 읽는다.
- 테스트를 추가하거나 실행하기 전 `docs/testing.md`를 읽는다.

## 불변 조건

- 정상 데스크톱 클라이언트는 원격 전체 트리를 주기적으로 조회하지 않는다. Dropbox longpoll과 cursor catch-up이 정상 경로다.
- 시작·cursor reset·와처 오버플로·명시적 복구 때만 전체 스냅샷 또는 로컬 전체 스캔을 한다.
- 원격 cursor는 변경을 모두 멱등 적용한 뒤에만 SQLite에 전진시킨다.
- 삭제와 덮어쓰기는 직전 Dropbox revision과 작업 직전 metadata가 같은지 확인한 뒤 수행한다. 다르면 로컬 변경을 보존하고 원격을 우선 반영한다.
- 충돌 파일이나 디렉터리는 `*.local-conflict-UTC-device`로 보존한다. 상태 파일 삭제나 강제 덮어쓰기로 복구하지 않는다.
- 데스크톱 OAuth는 PKCE public client로 구현하고 app secret을 생성·저장·배포하지 않는다. OAuth token은 로그·명령행·저장소에 기록하지 않고 로컬 권한 제한 파일에서 읽어 rclone 자식에는 환경으로만 넘긴다.
- rclone은 최초 Dropbox→빈 로컬 다운로드와 이후 변경된 개별 경로 전송에만 사용한다. `rclone test changenotify` 같은 비공개·시험용 인터페이스에는 의존하지 않는다.
- 공통 동작은 `client-rust/`에 구현하고 OS 전용 차이는 설치·서비스 등록·숨김 자식 프로세스에만 둔다.
- Linux에서 실제 실행본을 바꿀 때는 빌드, 설치, 서비스 재시작, 프로세스와 왕복 동기화를 확인한다. macOS와 Windows는 코드를 읽어 확인한 상태와 실제 검증 상태를 구분해 보고한다.

## 설치와 전환

- Linux·macOS는 `client/scripts/setup-unix.sh`, Windows는 `client/scripts/setup-windows.ps1`만 사용한다.
- 최초 설치는 빈 로컬 staging 디렉터리에 Dropbox를 한 번 내려받고 그 결과의 cursor·로컬 metadata를 기준선으로 만든 뒤 동기화 루트로 전환한다.
- 기존 설치는 상태를 초기화하거나 전체 트리를 다시 전송·검사하지 않는다. 저장된 cursor와 로컬 metadata 기준선으로 밀린 delta만 처리한다.
- 구형 Cloudflare 상태와 새 Dropbox cursor 상태를 혼용하지 않는다. 새 기본 상태 파일은 `dropbox-state.sqlite`다.
- Dropbox App Console에서 사용자가 해야 할 일은 한 번에 한 단계씩 안내한다.

## 검증

- `cargo test --locked`
- `cargo test --locked -- --ignored stores_one_hundred_thousand_entries_incrementally`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo build --release --locked`
- 셸은 `bash -n`, PowerShell은 파서로 검사한다.
- longpoll 무인증 요청, cursor reset, OAuth refresh, 중복 이벤트, 동시 수정, 삭제 충돌, 재연결, Windows 콘솔 비표시를 다룬다.
