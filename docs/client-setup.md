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

## 3. 최초 다운로드와 이후 갱신

최초 설치에서 `~/cloud-storage`는 비어 있어야 한다. 스크립트는 다음 순서로 전환한다.

1. 빈 staging 디렉터리에 Dropbox 전체를 한 번 내려받는다.
2. 내려받은 로컬 metadata와 Dropbox snapshot의 경로·종류·크기를 대조한다.
3. 일치한 snapshot의 cursor와 로컬 metadata를 SQLite 기준선으로 저장한다.
4. staging 디렉터리를 `~/cloud-storage`로 옮기고 데몬을 시작한다.

기존 설치를 갱신할 때는 Dropbox를 다시 내려받거나 양방향 검사하지 않고 기존 SQLite 상태를 유지한다. 새 데몬이 저장된 cursor 이후 원격 변경과 저장된 로컬 metadata 이후 변경만 처리한다. Dropbox가 429를 반환하면 서버의 `retry_after` 동안 추가 요청 없이 기다린 뒤 같은 단계부터 재개한다.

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

Windows에서는 WinGet이 만든 `Links\rclone.exe` 심볼릭 링크 대신 그 링크의 실제 실행 파일 경로를 설정에 기록한다. 기존 설정에 링크가 남아 있어도 클라이언트가 시작할 때 실제 경로로 해석한다.
