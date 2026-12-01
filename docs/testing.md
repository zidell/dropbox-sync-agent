# 테스트

```bash
cd client-rust
cargo test --locked
cargo test --locked -- --ignored stores_one_hundred_thousand_entries_incrementally
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
```

스크립트:

```bash
bash -n client/scripts/setup-unix.sh
```

Windows에서는 PowerShell parser로 `setup-windows.ps1`을 읽고 syntax error가 없는지 확인한다.

필수 시나리오:

- longpoll에 Authorization을 보내지 않고 cursor와 timeout만 보내는지
- access token 401 뒤 refresh token으로 갱신하고 파일에 원자적으로 저장하는지
- `list_folder/continue`와 longpoll의 reset이 snapshot 복구로 이어지는지
- 같은 revision 이벤트를 다시 받아도 파일을 다시 전송하지 않는지
- 로컬 업로드 직전 원격 revision이 달라지면 conflict를 보존하는지
- 원격 디렉터리 삭제와 내부 로컬 수정이 겹치면 디렉터리를 보존하는지
- 네트워크 단절 뒤 같은 cursor로 재연결하는지
- 절전 복귀·네트워크 재연결 뒤 원격 cursor delta와 로컬 metadata delta를 함께 처리하는지
- API와 longpoll의 429 응답에서 `retry_after`를 지킨 뒤 같은 요청을 재개하는지
- 파일 와처 overflow 뒤 전체 로컬 스캔으로 회복하는지
- Windows GUI 실행본과 rclone 자식에 콘솔 창이 없는지
- Windows에서 실행 중인 파일이 삭제 공유를 막아도 검증된 임시 본문으로 덮어쓰고 복구 파일을 정리하는지
- 원격 적용 실패 뒤 새 longpoll 이벤트 없이 pending을 재시도하고, 그사이 바뀐 최신 remote metadata를 적용하는지

실계정 전환 검증은 작은 probe 파일을 Android/Dropbox 웹, 로컬 양쪽에서 각각 만들어 왕복 시간과 내용 일치를 확인한 뒤 probe를 삭제한다.
