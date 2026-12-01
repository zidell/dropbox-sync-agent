# 아키텍처

## 데이터 흐름

```text
Android Dropbox 앱 ──업로드──> Dropbox
                                  │
                     list_folder/longpoll
                                  │
                                  ▼
                       Rust 상주 클라이언트
                       ├─ cursor catch-up
                       ├─ SQLite 합의 상태
                       ├─ 네이티브 로컬 와처
                       └─ rclone 개별 경로 전송
                                  │
                                  ▼
                         ~/cloud-storage
```

Cloudflare 서버 계층은 없다. longpoll은 cursor만 보내며 인증 헤더가 필요하지 않다. 변경 신호를 받으면 인증된 `files/list_folder/continue`로 실제 metadata를 가져온다.

## 구성 요소

- `client-rust/src/dropbox.rs`: OAuth access token 갱신, snapshot, cursor continue, longpoll, metadata 변환.
- `client-rust/src/engine.rs`: 로컬·원격 3자 비교, 충돌 보존, rclone 개별 전송.
- `client-rust/src/daemon.rs`: 파일 와처와 longpoll 작업 스레드 조정.
- `client-rust/src/store.rs`: cursor, 로컬 기준선, Dropbox `rev/content_hash`, 미완료 작업을 SQLite에 저장.
- `client/scripts/`: 최초 OAuth, Dropbox→빈 로컬 1회 다운로드, 빌드, OS 서비스 전환.

## 정상 실행 순서

1. 시작 시 SQLite cursor로 `list_folder/continue`를 호출해 오프라인 동안의 변경을 즉시 따라잡는다.
2. 로컬 전체 스캔으로 종료 중 생긴 로컬 변경을 찾는다.
3. longpoll을 시작한다. 변경이 없으면 60초 뒤 연결만 갱신하고, 변경이 생기면 즉시 반환한다.
4. 원격 변경은 임시 파일로 내려받아 같은 파일시스템에서 rename한다.
5. 로컬 와처 변경은 debounce 후 해당 경로 metadata를 다시 읽고 rclone으로 그 경로만 전송한다.
6. 절전 복귀나 네트워크 재연결 뒤에는 저장된 cursor로 원격 delta를 받고, 저장된 로컬 metadata와 현재 폴더 metadata의 차이만 다시 적용한다.

Dropbox는 경로를 대소문자 비구분으로 취급하면서 부모 폴더의 대소문자 변경을 자식 `path_display`에 바로 반영하지 않을 수 있다. 최초 기준선과 cursor reset snapshot은 로컬에 이미 존재하는 경로의 대소문자를 정본으로 원격 metadata를 매핑하고, 이후 이벤트도 저장된 로컬 부모 경로에 맞춘다. Linux 로컬에 ASCII 대소문자만 다른 두 경로가 함께 있으면 Dropbox에 무손실로 표현할 수 없으므로 초기화를 거부한다.

## 인증

설치 스크립트가 데스크톱 public client용 OAuth Authorization Code + PKCE를 직접 한 번 실행한다. 사용자는 자기 Dropbox 앱의 공개 식별자인 App key를 설치 시 입력하며, 저장소에는 특정 앱의 key를 포함하지 않는다. App secret은 만들거나 클라이언트에 배포하지 않는다. Refresh token은 권한 제한 JSON 파일에 저장하며, Rust 클라이언트는 app key만으로 짧은 access token을 갱신한다. rclone에는 전용 설정 파일의 backend 종류와 app key·token 환경변수만 전달한다.

## OS 범위

동기화 엔진은 Linux·macOS·Windows 공통이다. Linux는 systemd user service, macOS는 LaunchAgent, Windows는 로그인 예약 작업을 사용한다. Windows의 rclone 자식은 `CREATE_NO_WINDOW`로 실행한다.
