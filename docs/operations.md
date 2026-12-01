# 운영

## 로그에서 정상으로 보는 항목

- `initial sync ready`: 시작 catch-up과 로컬 복구 스캔 완료.
- `Dropbox event sync complete`: longpoll이 깨운 원격 변경 적용.
- `local watcher sync complete`: 로컬 변경 업로드.

변경이 없을 때는 longpoll 재연결마다 로그를 남기지 않는다.

## 장애

- `Dropbox longpoll failed`: 5초 뒤 자동 재연결한다.
- `Dropbox catch-up failed`: cursor는 전진하지 않으며 다음 longpoll에서 다시 시도한다.
- `Dropbox retry failed`: pending 원격 작업을 5초 뒤 다시 시도한다. 실행 중인 파일처럼 잠금이 오래 유지되면 같은 임시 다운로드를 재사용한다.
- `Dropbox retry sync complete`: pending 원격 작업과 cursor catch-up이 완료됐다.
- `reset`: 전체 원격 snapshot 비교 후 새 cursor로 복구한다.
- `the initial Dropbox download and local tree are not aligned`: 최초 다운로드 도중 Dropbox가 바뀌었거나 다운로드가 완전하지 않다. 빈 로컬에서 설치를 다시 실행한다.
- `local-conflict`: 동시 수정이나 원격 삭제와 로컬 수정이 겹쳤다. 양쪽 내용을 보고 수동 정리한다.

## 수동 점검

```bash
cloud-storage-sync doctor
cloud-storage-sync scan
cloud-storage-sync run
```

정상 운영에서 state를 지우거나 전체 `bisync --resync`를 실행하지 않는다.
