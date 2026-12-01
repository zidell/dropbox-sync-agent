# 클라이언트 설치

## 1. Dropbox 앱 준비

Dropbox App Console에서 scoped access, Full Dropbox 앱을 만들고 `files.metadata.read`, `files.metadata.write`, `files.content.read`, `files.content.write`, `sharing.write`, `account_info.read` 권한과 OAuth redirect URI `http://localhost:53682/`를 등록한다. 설치 스크립트가 공개 App key를 처음 한 번 묻는다. `DROPBOX_APP_KEY` 환경변수로 전달할 수도 있다. 데스크톱 public client이므로 App secret은 사용하거나 각 컴퓨터에 배포하지 않는다.

Full Dropbox가 필요한 이유는 Android 공식 앱의 `Camera Uploads`처럼 앱 전용 폴더 바깥의 경로도 직접 동기화하기 위해서다.

## 2. 설치 스크립트

Linux·macOS:

```bash
bash client/scripts/setup-unix.sh
```

Windows:

```powershell
& .\client\scripts\setup-windows.ps1
```

스크립트가 PKCE verifier를 일회성으로 생성한 뒤 브라우저 OAuth를 연다. 사용자는 최초 설치 때 계정 승인만 한 번 한다. Refresh token은 사용자 전용 설정 폴더에 저장되며 이후 access token을 자동 갱신한다. 권한이나 계정을 바꿀 때만 `--reconfigure`/`-Reconfigure`를 쓴다.

## 3. 최초 병합

스크립트는 다음 순서로 전환한다.

1. Dropbox에만 있는 경로를 로컬로 `--ignore-existing` 복사한다.
2. 로컬에만 있는 경로를 Dropbox로 `--ignore-existing` 복사한다.
3. 양방향 `rclone check --one-way`로 내용 hash까지 통과시킨다.
4. 기존 서비스 중지 후 1~3을 다시 수행한다.
5. `config.next.json`과 `dropbox-state.next.sqlite`로 새 실행본의 doctor, scan,
   Dropbox cursor 초기화를 완료한다.
6. 기존 설정·상태·실행본을 timestamp 백업한 뒤 검증된 staged 파일을 한 번에
   설치하고 데몬을 시작한다.

같은 경로의 내용이 다르면 검사에서 멈추며 어느 쪽도 덮어쓰지 않는다.
전체 트리 병합은 rclone fast-list와 보수적인 API·전송 동시성 제한을 사용한다.
Dropbox가 429를 반환하면 서버의 `retry_after` 동안 추가 요청 없이 기다린 뒤
같은 단계부터 재개한다. staged 초기화가 끝나기 전에는 기존 설정과 실행본을
바꾸지 않는다.

## 4. 정상 상태 확인

Linux:

```bash
systemctl --user status cloud-storage-sync.service
journalctl --user -u cloud-storage-sync.service -n 50 --no-pager
```

macOS:

```bash
launchctl print "gui/$(id -u)/com.zidell.cloud-storage-sync"
```

Windows:

```powershell
Get-ScheduledTask -TaskName cloud-storage-sync
Get-ScheduledTaskInfo -TaskName cloud-storage-sync
```

설정 위치는 Linux `~/.config/cloud-storage-sync`, macOS `~/Library/Application Support/cloud-storage-sync`, Windows `%APPDATA%\cloud-storage-sync`다. 새 상태 파일은 `dropbox-state.sqlite`다.
